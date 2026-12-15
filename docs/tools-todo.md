# Built-in tools: review and to-do

Reviewed 2026-12-14 for BigTinyV3, from the point of view of a ~35B model: what each tool costs in context,
what it returns, and how it fails. The tool lists came from the bundled servers themselves (`tools/list`
over stdio), and the results from sample calls in a temporary folder, using neutral public queries and pages
and no Brave key.

Every item below also helps large models (fewer tokens, fewer calls, cleaner input). Only focused reading
changes behaviour, and it is opt-in.

## What the model is given

| Server | Tools | Definitions |
|---|---|---|
| kitty-tools | 26 (plus 4 visualization tools, off by default) | ~16,600 chars, ~4,150 tokens |
| kitty-web | 4 | ~5,700 chars, ~1,400 tokens |
| kitty-wasm | 4 | ~6,500 chars, ~1,600 tokens |

The tool gate trims this per chat, but every tool it offers is read on every turn.

## Findings

1. **Keyless search returns off-topic results.** "tokio select macro cancellation safety" returned Tokyo
   (Wikipedia, Britannica), the band Tokio and the Japanese group TOKIO: DuckDuckGo answered `blocked` and Bing
   matched "tokio" alone. Asking for 8 results still used Bing alone; 4 of 8 were off-topic. Nothing tells the
   model the search failed. Brave is off by default, and the research study measured Brave against the keyless
   engines at 8.8% → 25.5% (oneshot).
2. **Reading's budget is sized for transport, not for a model.** A 15-page PDF read with no arguments returned
   ~43,000 characters (~10,700 tokens) in one call. The readers stop at `RESPONSE_BUDGET_BYTES` (80 KiB, ~20,000
   tokens) and say where they stopped, which keeps the JSON whole; behind that, the engine cuts any tool result
   at `MAX_TOOL_OUTPUT_BYTES` (100 KiB). Neither limit is about what a model can attend to.
3. **Keyword search works by page, not by passage.** `lean_pdf_read_text` with `query` and `lean_doc_search`
   both returned 9 whole pages (~6,400 tokens) for "multi-head" in that PDF.
4. **A page is read from the top.** A 32,000-character Wikipedia article returned its first 12,000 characters,
   starting with the infobox. The only way to target a part is a keyword filter that must match exactly.
5. **Extraction noise.** The infobox kept its values without their labels ("Google", "June 12, 2017");
   citation markers (`[\[1\]](#cite_note-…)`) and link-title residue (`"Transformer (deep learning)")`) came
   through; table cells are padded with spaces to a common width.
6. **Results are Markdown escaped inside a JSON string**, so newlines and quotes arrive as escapes: harder to
   read and more tokens than plain text.
7. **Two Python tools are the same tool.** `execute_math_python` and `wasm_python_run` are aliases, both
   offered, ~600 tokens each of identical text in capitals ("YOU HAVE A SANDBOXED PYTHON 3 RUNTIME"). The
   `variables` parameter's description leaks implementation notes (a llama.cpp grammar workaround,
   `wasm_math_mcp.py`).
8. **A schema bug.** `lean_analyze_workspace` marks `max_depth` required while its description says to omit
   it, so a model that must fill required fields invents a value.
9. **Many small tools for one job.** Four scratchpad tools and four cache tools, and the scratchpad is shared
   across every chat. Five separate readers, where the researcher's PDF gap showed models choosing the wrong
   one.
10. **Descriptions say how a tool works, not when to use it.** `lean_web_scrape`'s is 1,283 characters about
    engines, fallbacks and the Wayback Machine; `lean_web_search`'s is mostly engine selection.
11. **Small things.** A domain that does not resolve reports "Failed to communicate with the server" (it should
    say the URL is probably wrong and suggest searching). Cached files live under `lean-goose-mcp`, a Goose-era
    name, and paths mix `/` and `\`.

Error messages are otherwise good: a code, a message and a usable hint (`PATH_OUTSIDE_HOME` names the
readable folders).

## To do, in priority order

1. **Budgets and passages for reading.**
   - A PDF or document read defaults to its outline plus a fixed character budget, with a way to continue, as
     file reads already work (200 lines a page).
   - Keyword search returns the matching paragraphs with their page numbers, not whole pages.
   - The engine cuts an oversized result at a clean boundary and says how to get the rest.
   - Quick and deep modes for reading long documents: see "Reading budgets" below.
2. **Focused reading.** An optional `focus` (a question) on scrape and the readers returns the outline plus the
   passages that best match it, ranked by relevance rather than exact keywords.
3. **Keyless search that notices when it fails.** Score each result by how much of the query it covers and drop
   the off-topic ones; when too few remain, retry once with the distinctive terms quoted, else tell the model
   plainly that the results were poor. Find out why DuckDuckGo blocks even a single query; consider a third
   keyless engine or a user-supplied SearXNG server.
4. **Documents in one call.** When scrape downloads a PDF or Word file, return its outline and first (or
   focused) passages at once, with its `document_id`. kitty-web can link `kitty-doc`, as Bacon does. This
   removes the two-step chain behind the researcher's PDF gap.
5. **Clean up the tool list.** Drop the duplicate Python tool and rewrite the other calmly. Fix `max_depth`.
   Start each description with when to use the tool and what it returns (roughly halving the web ones). Merge
   the scratchpad and cache tools into one per-chat notes tool and leave cache management out of the default
   set. Later, one `lean_read` that dispatches on file type, keeping the specialized readers for unusual cases.
6. **Plain-text results.** A short header plus Markdown instead of escaped JSON. One shared change covers every
   tool, but anything that parses results today (Kitty's cards included) has to move with it.
7. **Cleaner page extraction.** Keep infobox labels; drop citation markers and link-title residue; stop padding
   table cells.
8. **A test suite for the tools.** Fixed queries with known good results and documents with known answers,
   scored on relevance, tokens used and calls needed, with and without Brave. Model-independent and cheap;
   shows whether each change helped.

## Reading budgets

Replaced by a single approach with no quick/deep split: a deterministic document index (map, term and
object indexes, numbered passages) read through three tools. See `docs/DOCUMENT_INDEX.md`.
