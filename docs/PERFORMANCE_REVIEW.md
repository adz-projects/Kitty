# Performance review (v1.6.1, 2026-12-21)

A review of Kitty, the engine and the plugins with two questions in mind: how
to make the code faster, and how to get more out of every token a model reads
or writes.

**Method.** The code was read, provider behaviour was checked against the
providers' own documentation, and totals were taken from a read-only copy of a
real engine database (deleted afterwards). The database figures span older
versions, so they are indications, not benchmarks. No tests or live provider
calls were part of the review itself.

**Result in one line.** The app side is in good shape; the largest gains are in
how requests are built. The engine often pays full price for text it could have
cached, and trims long chats before they are summarised.

Progress on each item is in [Status](#status) at the end.

## A. Fix first

1. **Claude prompt caching is off, and nothing in the repo turns it on**
   ([config.rs](../BigTinyV2/daemon/src/config.rs), `anthropic_cache_control`).
   - Every step on a direct Claude connection resends the whole chat at full
     price. Cached reads cost 10% of that, or less on the newest models.
   - Turning it on is not enough. The marker goes *before* the latest tool
     result ([anthropic.rs](../BigTinyV2/daemon/src/provider/anthropic.rs),
     `apply_history_cache_breakpoint`), so each result is paid for in full once
     and then again as a cache write.
   - **Fix:** on by default, with the marker on the last block.

2. **Models that need cache markers never get them through OpenRouter**
   ([openai_compat.rs](../BigTinyV2/daemon/src/provider/openai_compat.rs)).
   - OpenRouter's docs say Claude and listed Qwen models need explicit markers.
     14 Claude Haiku 5.5 calls sent about 131,000 prompt tokens with 0% cached.
   - **Fix:** add the markers, and send `session_id` so a chat stays on the same
     upstream provider.

3. **Every chat loses most of its cache at the second message**
   ([builder.rs](../BigTinyV2/daemon/src/agent/context/builder.rs), Layer 4).
   - The first message is sent as a normal user message, then moves into the
     system section from turn 2. Everything after that point is read again.
   - The first call of turn 2 was 31% cached, against 85% for calls within a
     turn. The existing determinism test misses this case.
   - **Fix:** leave the message where it is until compaction folds it away.

4. **Long chats lose content before it is summarised**
   ([compaction.rs](../BigTinyV2/daemon/src/agent/compaction.rs),
   `live_tail_budget` and `compaction_high_water`).
   - Recent history is capped at 24,000 tokens on any large window. Compaction
     starts much later: about 120,000 on a 200k model and 600,000 on a 1M model.
   - In between, tool results shrink to stubs and whole older exchanges are
     dropped without a summary. The cut-off also moves, which breaks the cache.
   - 69 main chats were past 24,000 tokens; one had ever been compacted.
   - **Fix:** scale the cap with the window, and compact before anything is
     dropped.

5. **Some models may be treated as having a 64,000-token window**
   ([context_window.rs](../src-tauri/src/bigtiny/context_window.rs)).
   - Six provider entries with a model set, including `qwen3.8-flash`, had no
     context length in the engine, which then assumes 64,000.
   - **Fix:** find out why detection leaves these empty, and say so in Settings.

## B. More capability per token

6. **Reasoning is paid for and stored, but never sent back.**
   - In a tool loop the model has to work out its plan again at each step. The
     database held roughly 2 million tokens of stored reasoning, more than all
     assistant text (1.7 million).
   - Anthropic says Claude loses that reasoning when it is dropped. DeepSeek's
     docs say it must be returned when tools are in use, though calls evidently
     succeed without it.
   - **Fix:** return it, per provider. Newer Claude models can reject returned
     thinking if earlier messages changed, so this must be coordinated with
     trimming.

7. **Older Claude models ignore the thinking level whenever tools are on**
   (`anthropic_thinking`).
   - This affects models on the older budget-style thinking, such as Opus 4.5
     and Haiku 4.5. Their output is also capped at 4,096 tokens by default, which
     can cut off long file writes.
   - **Fix:** raise the cap; thinking with tools depends on item 6.

8. **A hidden 2,048-token reasoning cap starts at step 2 on OpenRouter**
   ([loop_.rs](../BigTinyV2/daemon/src/agent/loop_.rs),
   `INTERMEDIATE_STEP_REASONING_CAP`).
   - It applies when no thinking level is chosen. It can switch reasoning on for
     models where it was off, or push effort-based models to a low level just as
     the work gets harder.
   - **Fix:** remove it, or use one setting for the whole turn.

9. **Document search returns whole pages, even when nothing matches**
   ([server.rs](../plugins/kitty-tools/src/server.rs), `lean_doc_search`).
   - It returns up to 50 full pages or 80 KB, and one matching word is enough.
     The average was 5,487 tokens and the largest 31,467.
   - With no match, it sends the top of the document instead. Seven misses cost
     about 51,000 tokens. PDF reads and web scrapes with a query do the same.
   - **Fix:** return 5–10 short passages with positions, rank rare words higher,
     and return only a short message on a miss.

10. **PDF reads are too large by default.**
    - They averaged 6,512 tokens and reached 31,242. A read allows 80 KB, while
      text files stop at 24 KB.
    - **Fix:** smaller default reads, with the outline first for long PDFs.

11. **Tool definitions take about 12,400 tokens per request before the engine's
    own tools** (estimated from character counts).
    - The largest are `lean_excel_write` (about 1,470), the SVG tool (1,390) and
      `lean_web_scrape` (780).
    - Tools are only narrowed per chat if a decision model is set up.
    - **Fix:** default groups that load on request; remove `wasm_run_module` and
      `wasm_guest_status` (about 440 tokens, almost never used); hide
      `lean_read_image` from models without vision.

12. **Web search results carry about 19% JSON overhead.**
    - Search is the largest source of tool text: 2.16 million tokens in total.
    - **Fix:** plain numbered text (title, URL, date, snippet) without the engine
      and query details.

13. **About 19% of page reads fail with an HTTP error** (278 of 1,433).
    - Each failure costs a full model step.
    - **Fix:** try the fallback sources before returning, and suggest other URLs
      from the last search.

14. **Trimmed results don't say how to get the content back.**
    - They keep 400 characters from each end.
    - **Fix:** include the `document_id`, page range or saved path so the model
      can search instead of rereading.

15. **The default prompts miss some working advice.** The engine's own line
    (`BASE_PERSONA`) gives none; Kitty's built-in prompt says to act and to check,
    but not the points below.
    - **Fix:** test 100–150 tokens on making independent calls together,
      searching before reading, and saving drafts early. Measure it before
      keeping it.

16. **Token counts use one OpenAI tokenizer for every model.**
    - Limits can therefore trigger early or late on Qwen, Claude and DeepSeek.
    - **Fix:** adjust the estimate per model from the usage each provider reports.

## C. Faster code

17. **Usage logging rewrites the chat's whole metadata on every model call**
    ([stats.rs](../BigTinyV2/daemon/src/agent/context/stats.rs)). It holds up to
    100 usage entries, reaches about 23 KB, and is parsed again on each session
    load. **Fix:** give usage its own table.

18. **Messages and tool lists are copied several times per step.** The Claude
    path copies the full message list about three times, including any images.
    **Fix:** share unchanged messages, and build the tool list once per turn.

19. **A 30-second wait for the first response may be too short for self-hosted
    models** (`RESPONSE_HEADERS_TIMEOUT`). A long uncached prompt could time out
    and restart. Not confirmed: when llama-server sends its headers was not
    settled. **Fix if confirmed:** allow several minutes for self-hosted servers.

20. **A quick follow-up message cancels background compaction and learning.**
    Fast back-and-forth chats can keep postponing both. **Fix:** let short jobs
    finish, or resume them.

21. **An engine restart makes the next prompt uncached**, because workspace
    snapshots live only in memory. **Fix:** store them with the session.

22. **Cost estimates use a flat $3 per million tokens and ignore caching.**
    **Fix:** use real prices and show the cached percentage per chat.

23. **The main window loads one 791 KB script**, with no on-demand loading.
    **Fix:** load Settings and the setup wizard when opened. A small gain.

## Already good

- **Streaming and display:** text updates are batched, finished Markdown isn't
  redrawn, and long chats draw only what is visible.
- **Python sandbox:** compiled modules are cached in memory and on disk.
- **Memory lookups:** they run in parallel, and embeddings are cached.
- **Database settings:** they suit this workload.

## Status

Updated 2026-12-21. "Done" means built and covered by automated tests; none of
it has been tried against a live provider yet. How each part works is in
[prompt_determinism.md](../BigTinyV2/prompt_determinism.md) and
[VERSIONS.md](VERSIONS.md) ("Kitty 1.7.0").

| Item | State | What changed |
|---|---|---|
| 1 | Done | Claude caching is on by default, with marks at the end of the system prompt and of the whole prompt. |
| 2 | Done | The same marks go to Claude and Qwen through OpenRouter, and each chat sends a `session_id`. |
| 3 | Done | The first message stays where it was sent until compaction folds it. |
| 4 | Not started | |
| 5 | Done | Windows come from the catalog for hosted models and from the server for self-hosted ones, for every setup and not only chatted ones. Settings says when a window is unknown. |
| 6 | Done | Reasoning goes back to the model that wrote it. Self-hosted servers get it since 1.7.2 when their chat template keeps it; for the rest it could break the cache (`echo_reasoning`). |
| 7 | Done | Thinking works with tools on older Claude models, and the default reply limit is 16,384 tokens. |
| 8 | Done | The hidden cap is gone; one setting holds for the whole turn. |
| 9 | Done | At most 8 short passages with positions, rare words first, and only a message on a miss. |
| 10 | Done | See below. |
| 11 | Done, except the default | See below. |
| 12 | Not started | |
| 13 | Done | One retry for a busy site, cleaned-up addresses, a second archive lookup, then what the chat's own searches hold. |
| 14 | Not started | |
| 15 | Left alone for now | The owner's decision, 2026-12-21. |
| 16 | Done | Counts are corrected per model from the usage replies report. |
| 17 | Done | Usage has its own table; old entries move over. |
| 18 | Done | One copy of the messages per request instead of about three. |
| 19 | Not started | Unconfirmed. |
| 20 | Done | Background work is no longer cancelled. On a server that answers one request at a time it waits for the turn. |
| 21 | Done | The folder listing is stored with the session for a day. |
| 22 | Done | The provider's own reported cost, else OpenRouter's prices, else no figure. Message info shows a chat's cost and cached share. |
| 23 | Not started | |

**Item 10: PDF reads.** The limit counts text, not bytes: about 34,000
characters without whitespace, roughly 13 full pages, so layout no longer uses
it up. If less than half as much again is left, the read simply finishes the
document. A long PDF also returns its outline, and asking for a page range
still reads up to 80 KB at once, so thorough reading takes no more calls than
before when the model asks for what it needs.

**Item 11: tool groups and the cache.** Yes, it can be detected. Every reply
says how much of the prompt was cached, and llama-server also says how long the
rest took to read. The engine learns two things per model from that: reading
speed, and how much of the cache survives a changed tool list. If another
change would cost more than about 5 seconds or 2 cents, the tool list is left
alone: the new group's definitions arrive as a tool result at the end of the
prompt, and the model calls those tools through one fixed tool, `use_tool`. The
group joins the list the next time the cache is lost anyway. Until there is a
measurement, a self-hosted server is assumed to be slow.

The two unused Python tools are gone from the list, and models known not to
read images are no longer offered the image reader. Groups still need a
decision model to be set up; making them the default without one was not done.
