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
3. **Keyless search that notices when it fails.** Done in kitty-web 1.6.0: Firecrawl's key-free search with
   Wikipedia replaced DuckDuckGo and Bing, which are now a last resort whose off-topic results are dropped
   (`relevance.rs`); a search with only junk says `NO_RELEVANT_RESULTS`.
4. **Documents in one call.** When scrape downloads a PDF or Word file, return its outline and first (or
   focused) passages at once, with its `document_id`. kitty-web can link `kitty-doc`, as Bacon does. This
   removes the two-step chain behind the researcher's PDF gap.
5. **Clean up the tool list.** Partly done (2026-12-16): `wasm_python_run` is gone and
   `execute_math_python`'s description is rewritten calmly; `max_depth` is optional in the schema; the
   reader, writer, shell and web descriptions now start with what the tool is for and what it returns,
   with routing detail moved into code comments. Still open: merge the scratchpad and cache tools (see
   "Python sandbox and scratchpad" below) and, later, one `lean_read` that dispatches on file type,
   keeping the specialized readers for unusual cases.
6. **Plain-text results.** A short header plus Markdown instead of escaped JSON. One shared change covers every
   tool, but anything that parses results today (Kitty's cards included) has to move with it.
7. **Cleaner page extraction.** Keep infobox labels; drop citation markers and link-title residue; stop padding
   table cells.
8. **A test suite for the tools.** Fixed queries with known good results and documents with known answers,
   scored on relevance, tokens used and calls needed, with and without Brave. Model-independent and cheap;
   shows whether each change helped.

## Python sandbox and scratchpad (assessed 2026-12-16)

From the code and from how Kitty's own chats used the tools: tool names and outcomes counted in a read-only
snapshot of the engine database, 190 chats with tool calls between 2026-08-31 and 2026-12-16. For scale, web
search was called 2,308 times and file reads 264.

### Python (`kitty-wasm`)

- **Used, and it works.** `execute_math_python` (with the old alias): 26 calls in 10 chats; 21 succeeded, in
  120-430 ms (one 1.1 s). `variables` and `timeout_s` were never passed. Scripts ran to 9,000 characters.
- **The failures are file paths.** 4 of 5 were Python's "No such file" (WASI errno 44): the code opened a
  Windows path, or `/`, without mounting the folder (`workspace`), and the model recovered by passing it on
  the next call. The other failure was the interpreter not yet installed, before it was bundled.
- **Security gap: `workspace` is not checked against the chat's folders.** It is mounted read-write, and
  kitty-wasm only requires it to be inside the home folder. Kitty's auto-approval (`approvals.rs`,
  `target_paths`) and the engine's containment check (`agent/sandbox.rs`, `extract_candidate_paths`) know
  neither `workspace` nor `module_path`, so a call that mounts the whole home folder and deletes files in it
  is approved without asking. Fix: add both keys to both lists, and treat `execute_math_python` and
  `wasm_run_module` with a `workspace` as write tools in the engine.
- **Standard library only.** CPython 3.12.0 (VMware Labs' WASI build, December 2023), no packages; a
  `site-packages` folder is mounted if the user makes one, but none is shipped. A spreadsheet cannot be opened
  inside the sandbox (no openpyxl), so table work means reading rows out with `lean_excel_read_rows` first and
  pasting them into the code. Pure-Python packages would work: openpyxl, python-dateutil, tabulate.
  NumPy and pandas would not (C extensions).
- **Limits:** 60 s by default (300 at most), 512 MB of memory on desktop, 50 KB of code, a 256 KB result,
  output kept as its first 20 KB and last 25 KB. Fine for what it was used for.
- **`wasm_run_module` was never called, and `wasm_guest_status` once** (to install the interpreter, which
  `execute_math_python`'s `install` argument also does). Together about 1,600 characters (~400 tokens) of
  every turn's tool list.

### Scratchpad and cache (`kitty-tools`)

- **Not used.** The four scratchpad tools: 18 calls, all on one day (2026-09-26, in 3 chats). The four cache
  tools: 2 calls, the same day. About 2,900 characters (~740 tokens) of the tool list.
- **One scratchpad for every chat.** Keys from all chats, schedules and delegates share one JSON file
  (`~/.cache/kitty-tools-scratchpad`), so one chat can read or overwrite another's notes; the description asks
  the model to prefix keys to avoid it. It is the only memory a model can write that the user never sees.
  **Fixed 2026-12-18:** each chat has its own scratchpad, downloads and saved searches
  (`docs/PLUGINS.md`, "Each chat's tool files").
- **Each chat already has a folder.** Notes for a long task fit in a file there (`lean_file_append`, whose
  description already calls it the tool for a running log), are kept per chat, and can be opened by the
  user.
- **The cache tools manage files the tools themselves put there**: downloads from `lean_web_scrape`, which come
  back as a `cached_path` that the readers open directly. Clearing old files is housekeeping for the program,
  not a decision for the model.

### Recommendation

1. Fix the `workspace` check first (small, and the one real risk). **Done 2026-12-18**, with items 4 and
   more: the engine refuses a `workspace` outside the session's folders and fills in the chat's folder when
   none is given; Kitty's approvals check `workspace` and `module_path`; the download cache is open
   read-only at `/cache`; host paths of both folders work inside the code; a file error says where files
   are.
2. Take the four scratchpad and four cache tools out of the tool list, keep the code, and clear cached files
   older than a few days at start-up. Leave the scratchpad file on disk.
   **Done 2026-12-18/19:** the scratchpad tools are off (the engine's task plan replaces them), and so are
   `lean_cache_view`, `_delete` and `_clear`. `lean_cache_list` stays, now with each download's path and
   source URL, to find a download again after compaction. The engine clears a chat's downloads and saved
   searches once the chat has been idle for 24 hours, and a read of a cleared file names the URL to fetch
   again.
3. Take `wasm_run_module` and `wasm_guest_status` out of the tool list too (about 400 tokens).
   **Done 2026-12-21.**
4. When `execute_math_python` fails to find a file, say that files are reached by passing `workspace` and
   opening them under `/work`. Done with item 1.
5. Consider shipping openpyxl (pure Python, MIT) in the sandbox's `site-packages`, so a model can read a
   workbook in code.

## Reading budgets

Replaced by a single approach with no quick/deep split: a deterministic document index (map, term and
object indexes, numbered passages) read through three tools. See `docs/DOCUMENT_INDEX.md`.
