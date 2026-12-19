Stage 2 of 2 (Wave 2 — Targeted Gap-Fill): STRUCTURED RETRIEVAL & LOSSLESS FACT PACK (do NOT write final report prose yet).

Research brief:
{{task}}

Execute targeted gap-fill retrieval (budget: **6–8 tool calls**, hard cap: 12; never call `request_more_steps`):
- Execute **only** the Empty / Thin Cell gap-fill queries from the end of Wave 1 above to cover missing countries/entities, under-explored sectors/categories, primary empirical statistics, and foundational theoretical scholarship. Do not re-search already covered items.
- Prefer direct primary sources: `lean_web_scrape` for HTML pages, `lean_web_search_read_chunk` for truncated search results, `lean_web_find_document` / `lean_pdf_read_text(cached_path)` for PDFs, and `lean_doc_search` / `lean_doc_read_chunk` to locate exact figures inside long documents.
- **Retrieval-time cutoff filter:** Check publication dates and URL year paths (`/2024/`, `/2025/`, `/2026/`) immediately; reject any post-cutoff or prohibited source before logging it.

Output ONLY a compact, **lossless Fact & Source Pack** containing **new** evidence from Wave 2:
- **Evidence Entries (`[E20]`, `[E21]`, ... or continuing Wave 1 numbering):** Every concrete verified detail—exact program/tool names, categories/types, payment/delivery cadences, exact statistics/percentages, sample sizes, dates, named empirical studies, foundational theorists + their exact causal mechanisms, short verbatim primary quotes, and exact URLs. Never compress away numbers, proper nouns, or quotes.
