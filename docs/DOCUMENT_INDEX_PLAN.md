# Plan: the document index in Kitty's tools

Status: phases 1 and 2 built and tried on 2026-12-29. The trial did not earn the switch, so the tools stay off and phase 3 is not built; results are in `DOCUMENT_INDEX.md`, "Fourth round". The design is `DOCUMENT_INDEX.md`; this is how it ships.

Three phases, each its own commit and each useful alone. **Stop after each phase and report.** Phase 3 is built only if phase 2's trial earns it.

| Phase | What ships | Touches |
|---|---|---|
| 1 | `doc_open`, `doc_find`, `doc_read` in kitty-tools, behind a switch that is off | kitty-docindex, kitty-tools, engine lists |
| 2 | A scraped page that does not fit in one reply is also saved whole, and the reply names the file | kitty-web, engine |
| 3 | The reply carries the page's outline | kitty-web, kitty-docindex features, engine |

## What was measured

From 117 distinct pages read in the search-notes trials (`evals/harness_tune/runs/search_notes`):

- Median length is about 14,700 characters. 15 pages are under 5,000, 34 are 5,000 to 12,000, and 68 are over 12,000.
- `lean_web_scrape` returns 12,000 characters for one page and 5,000 a page for `urls`, so 68 single pages would be cut, and 102 in a `urls` call.
- The prototype opened all 54 pages of 5,000 or more characters that we held whole or nearly so. Outlines were 1,100 to 1,700 characters at the median, 12 - 15% of the page. A debug build took 0.1 to 0.2 s a page.

## Rules for every phase

1. Do not rename or remove a tool. Existing tools' replies stay as they are except where a phase says otherwise.
2. Only `doc_open`, `doc_find` and `doc_read`. No `doc_write` or `doc_export`, in the tool list or in any text the model sees.
3. A session that cannot call `doc_open` and `doc_read` gets exactly today's scrape reply. That covers cartridges (`/deepresearch` must keep its tested conditions), specialists with a fixed tool list, other apps, and a user who has Kitty's tools server switched off.
4. Folders come from the call's own configuration (`InProcessConfig`, `chat_dir()`), never from `dirs::home_dir()` or process-wide variables. kitty-web and kitty-tools have separate configurations, so shared code takes folders as arguments.
5. `kitty-doc` stays on `default-features = false` (no PDF renderer), nothing starts a subprocess, and `panic = "abort"` stays out of these crates.
6. New tool descriptions use the three lines `Use for:`, `Not for:` and `How:`.
7. Nothing is tuned for one model, and there is no per-app switch for wording.

---

## Phase 1: the three tools in kitty-tools

### kitty-docindex

- **Features.** Add a `server` feature, on by default, holding `server.rs`, `main.rs`, the write and export code and `rmcp`. The library without it is what kitty-tools links.
- **Library API.** `open`, `find` and `read` functions that take a store, a scope and a document, and return `Result<String, Error>`. No path checks inside: the caller has already resolved and checked the path.
- **Card text.**
  - Remove the "To edit it: doc_write" line from `render::open`, or keep it only under `server`.
  - Let the caller pass a title and source URL. Without this, a saved page shows its hashed file name as its title.
- **Store.** One store per process, since one desktop process serves every chat.
  - Key every entry by scope and path, where the scope is the chat's folder. An id or file name is looked up only inside the calling scope.
  - Bound it by total size as well as count: start at 64 documents and about 64 MB of text, least recently used first.
  - Build a document once when several calls ask for it together.
  - Keep reading positions in their own map (256 entries), so opening other documents does not lose the place in this one.
- **Finding a document again.** When a document has been evicted, or the server has restarted, its id must still work.
  - `doc_open` appends one line, `{id, path, title, url}`, to `docindex.jsonl` in the chat's folder, beside `download-sources.jsonl`. The index itself is never written to disk: it is rebuilt from the file.
  - On a miss, look the id up there, check the path again as if it were new, and rebuild.
  - If the file has changed since, say so, give the new id, and do not carry the old reading position over.
  - If the file was cleared from `downloads/`, return the existing hint that names the URL to fetch again (`cleared_download_hint`).
  - A call with no chat folder uses memory only.
- **Replace the stale error** "ids are kept for the newest 8 documents".

### kitty-tools

- Add the dependency with `default-features = false`.
- Register the tools behind `KITTY_DOCINDEX_ENABLED`, as a field on `InProcessConfig` read like `scratchpad_enabled`. **Off by default** until the phase 2 trial is judged. Their definitions are about 3,100 characters, sent with every request that offers them.
- Run them through the existing `offload` and `guarded` wrappers.
- `doc_open` resolves its path, then calls `outside_home`, before touching the file. `doc_find` and `doc_read` do the same whenever they are given a path or load one from `docindex.jsonl`.
- Do not bring over the prototype's `locate()` search through every readable folder: it can match another chat's file. A bare name is looked for in the chat's folder, then in the chat's own `downloads/`.
- Successes are the plain text `render` produces. **Failures are the usual `error_response` JSON**: the engine recognises a failed call by `"status": "error"`, so a plain "Error: ..." would count as a success.
- The `Not for:` lines must say when the older readers are the better choice, for example `lean_pdf_read_text` for a known page range.

### Engine and Kitty

| Where | Change |
|---|---|
| `agent/sandbox.rs`, `qualify_relative_path_args` | Only `lean_*` tools have a relative `path` made absolute. Include `doc_open`. |
| `agent/checkpoint.rs`, `cannot_write` | Add the three names. |
| `agent/compaction.rs`, `READ_TOOLS`, `read_part`, `call_label` | Add `doc_open` and `doc_read`. `doc_read` has no `path`, so label it from `document` and `target`. |
| `agent/loop_.rs`, repeated-tool note | `doc_read` with `next` is a normal run of calls. Check that the note still reads sensibly. |
| `src-tauri/src/lifecycle/decider.rs` | List `doc_*` in the `core` group. |
| `src/lib/cartridges.ts`, `TOOL_ACTIVITY` | Add wording for the three tools. |

Leave the specialists' tool lists and the cartridges alone.

### Tests

- Markdown, PDF and Word: open, find (`text`, `numbers`, `tables`), and read by section, by passages and with `next`.
- 30 documents opened in one chat; the first id still works.
- An id still works from a fresh store on the same chat folder.
- Two chats with a file of the same name; neither can reach the other's by id or by name.
- The size bound holds across many chats.
- A changed file, a cleared file, and a path outside the allowed folders, including one written into `docindex.jsonl` by hand.
- `doc_read` with targets `s2.1`, `p12-p15` and `next` never raises an approval. `target` is on the engine's and Kitty's lists of path arguments.
- The tool list is unchanged with the switch off, and has exactly three more tools with it on (`tests/protocol.rs`).

---

## Phase 2: long scraped pages are saved whole

### The engine says when it applies

Add a second hidden argument beside `_kitty_chat`, for example `_kitty_docs: true`. It is set at dispatch for `lean_web_scrape` when **both** `doc_open` and `doc_read` are in this session's own tool list, after `tool_allow` and any gating. Remove whatever the model sent under that name first, as `with_chat_arg` does. `MCPManager` does not know the session's list, so the agent loop has to pass it.

Without the argument, kitty-web behaves exactly as it does today.

### kitty-web

When the argument is set, the page continues past what the reply returns, and the call has no `query`, `offset` or `path`:

1. Save the whole extracted Markdown in the chat's `cache_dir()` as `page-<hash>-<short name>.md`. Hash the final URL without its fragment, plus the options that change the text (`include_links`, `favor_precision`).
2. **Write only when the content differs.** The id depends on the file's modified time, so rewriting an unchanged page would break an id the model already holds.
3. Log the URL in `download-sources.jsonl` with the page title, once per file written. `doc_open` takes the card's title and URL from there.
4. Return **the same text as today**, plus `metadata.saved_path` and one sentence: the whole page is saved there, and `doc_open` shows its sections.

A page that fits in the reply is returned whole and not saved. In a `urls` call this is decided page by page.

If saving fails, return today's reply and log a warning. For a downloaded PDF or Word file, keep the reply and name `doc_open` as a reader when the argument is set.

No kitty-docindex dependency is needed here: the file is the handoff between the two processes.

### Tests

- With and without the argument: the reply without it matches today's exactly, for one page and for `urls`.
- The engine sets the argument only when both tools are offered: an ordinary chat, a session with `tool_allow`, a cartridge stage, and the tools server switched off. A value sent by the model is dropped.
- Short and long pages; `query`, `offset` and `path`; pages with the same name on different sites; the same page scraped twice keeps its id.
- A page saved by kitty-web opens in kitty-tools with its title and URL.
- `WebBudget::note_read` and Memorabilia's harvest see the same `status` and `data` as before.

### Trial, before the switch goes on for users

Use the harness with an isolated engine and Mistral 5 Nano, thinking high.

- **Two versions:** phase 1 and 2 off, and on.
- **Six prompts that give the model its URLs**, so no Brave searches are used. Three look up a fact deep in a long page, two compare several long pages, and one needs most of a long document.
- **Three runs of each**, 36 in all. At about 1.6¢ a run that is roughly 60¢.
- **Measure** correct answers (graded blind by Sonnet subagents), input tokens, tool calls, seconds, cost, and how often the tools were used at all.

Switch it on only if answers are at least as correct **and** input tokens fall by 15% or more, or if answers are clearly better at a similar cost. Otherwise leave it off and record why in `DOCUMENT_INDEX.md`.

When it goes on: set the switch for Kitty, add the tools to the `researcher` and Kitty's own specialists, and update `CLAUDE.md` (the tool count and the kitty-tools and kitty-web sections), `docs/PLUGINS.md` and `docs/VERSIONS.md`.

---

## Phase 3: the outline in the scrape reply

Build this only if phase 2's trial shows the model using the tools well but spending a call on `doc_open` each time.

- **A slim kitty-docindex.** Put the PDF, Office and dictionary code behind a `convert` feature that also carries `kitty-doc`. Today `text.rs` needs two escaping functions from `kitty-doc`, so move or copy those. This is about the size of the desktop `kitty-web.exe`. Android already links `kitty-doc` through kitty-tools.
- **The reply.** For a page that continues, return about its first 3,000 characters in `data`, and the outline, `document_id` and `saved_path` in `metadata`. Keep the outline out of `data`.
- **Thresholds** stay where paging starts today: 12,000 characters for one page, 5,000 a page in a `urls` call. Do not lower the first to 5,000: 34 of the 117 pages would go from one call to two.
- **Ids.** kitty-web writes the `docindex.jsonl` line, so `doc_find` works without `doc_open`.
- **Memory.** Memorabilia learns from `data`, which is now only the opening. When `metadata.saved_path` is set, the harvest must read that file instead.
- **Pages read.** The search notes tell the model how many results it has read. A page returned as an outline has loaded, so it is not a failure, but it counts as read only when `doc_read` opens it. The engine can match the call's `document` to the id and path in the scrape's metadata.
- **Trial.** The same six prompts against phase 2, by the same rule.

---

## Checks for every phase

- `cargo test` and `cargo clippy --all-targets` in each crate touched, and in `BigTinyV2/daemon` in debug, never `--release`. One cargo build at a time.
- `rustfmt` on the changed code only. Some of these files are not formatted throughout.
- The Android check in `src-tauri` when the NDK is set up: `cargo ndk -t arm64-v8a --platform 26 check --lib`.
- Report the size change of the kitty-tools and kitty-web executables.
- Do not rebuild or commit `src-tauri/binaries/` unless asked. Say which binaries are now out of date. From phase 1 on, any kitty-docindex edit makes the kitty-tools and engine binaries stale, because `build.py` hashes path dependencies.

## Not in this plan

- Replacing the older readers, or moving the converter into `kitty-doc`.
- `doc_write` and `doc_export`.
- Search by meaning, searching several documents at once, and spreadsheets.
- **Fixed alongside:** Memorabilia's harvest skipped pages read through `urls`, and any page whose reply carried an engine note after the JSON.
