# Prompt determinism

Providers cache a request's **prefix**: Anthropic and OpenAI price cached input
tokens far below fresh ones, and a llama-server slot reuses its KV cache for
every leading token that matches the previous request. Both only pay off if the
bytes at the front of the prompt stay identical from one call to the next. This
note records what the engine does to keep them identical, and the rules any
change to the prompt has to respect.

## What sits in the prefix, in order

1. **Tools.** Anthropic orders a request tools → system → messages; OpenAI-
   compatible servers and llama.cpp chat templates render the tools into the
   system block. Either way, *any* change to the tool list invalidates the
   whole conversation behind it. Some templates put request settings ahead
   even of the tools: NemoChonk (project-maya) renders
   `[MODEL_SETTINGS]{"reasoning_effort": …}` with any `response_format` from
   the second token, then `[AVAILABLE_TOOLS]`, so a change of effort or
   schema between two calls also misses the whole prompt.
2. **The stable head** (`agent/context/builder.rs`): persona, session
   override, writable-dirs hint, workspace snapshot, `[Original request]`
   anchor, then the compaction memory block (`[CONSOLIDATED PROJECT MEMORY]`).
3. **The live tail**: the messages after `compacted_through_rowid`.
4. **Memory blocks, stored in history**: the memory recall block (Adaptive
   Pathway + Memorabilia) is injected just before the user message it belongs
   to, and **stored on that message** (`messages.memory_block`). Every later
   turn re-emits it in the same place, so the previous turn's whole prompt is
   a byte-exact prefix of the next one. A block is injected only when it
   differs from the last stored one (the delta rule), so an unchanged memory
   costs nothing. Branches copy the stored blocks with their messages.
   (Before this, the block sat unstored before the newest message, and the
   next turn re-processed the whole previous exchange.) Pre-flight recall and
   the `<think>` thought seed are still tail-only and unstored.

## What keeps it stable

- **Recall is a function of stored state.** Given the same stored state and
  the same message (plus the chat's previous user message, which drives the
  trajectory extrapolation), both memory engines render the same block: no
  in-memory history, and nothing recall writes changes a later recall of
  the same turn. The self-tuning relevance floor reads a snapshot that moves
  only in the engines' nightly/heavy maintenance (each turn merely logs its
  cut, `recall::cut_log`); `[Check yourself]`'s streak is per chat and moves
  at turn end (`PathwayEngine::record_turn_end`); a judge verdict is cached
  per chat and message. A recall that misses its time budget still yields no
  block, which is the one remaining source of variation.

- **Tools are sorted by name** (`mcp/manager.rs`, `list_tools` /
  `list_tools_for_app`). Registration order would otherwise depend on which
  MCP server connected first. `CacheConfig::sort_tools` documents the intent;
  sorting is unconditional.
- **Slot pinning** (`id_slot`): a session always lands on the same
  llama-server slot, `fnv1a64(session_id) % parallel_slots`, for providers
  that set `ProviderConfig::parallel_slots`. FNV rather than `DefaultHasher`
  because the latter is not stable across Rust releases.
- **`cache_control` marks** (`CacheConfig::anthropic_cache_control`, on by
  default). Claude caches nothing without them, and OpenRouter passes them on
  to Claude and Qwen. Two: the end of the system block, which covers the
  tools, and the end of the prompt, which the next step and the next turn
  both extend. A one-off call (a title, a summary) sends none.
- **One upstream per chat.** OpenRouter gets a `session_id` and OpenAI a
  `prompt_cache_key`, both derived from the session id, so a chat returns to
  the server that holds its cache.
- **The first message stays where it was sent.** It used to move into the
  head from turn 2, which re-read everything behind it. Only compaction moves
  it now, into `[Original request]`, when the exchange it opened is folded.
- **Reasoning goes back only to the model that wrote it, in place**
  (`provider/reasoning_echo.rs`, `messages.reasoning_blocks`): Claude's signed
  blocks, OpenRouter's `reasoning_details`, DeepSeek's `reasoning_content`. A
  self-hosted server gets it when the chat template it reports at `/props`
  keeps the reasoning of every earlier reply, asked once; many templates drop
  it at each new message, which would change the prompt in its middle.
  `echo_reasoning` overrides.
- **The folder listing is kept with the session** (`workspace_snapshot`, for a
  day), so the first message after an engine restart starts with the same
  bytes, and a branch starts with its parent's.
- **Per-chat tool groups** (`agent/tool_gate.rs`, when an app configures a
  decision model with tool gating on): a chat's tool set is decided once and
  only ever **grows**; it is re-decided, and may shrink, only at a moment when
  the cache is already cold:
  - compaction has advanced `compacted_through_rowid` (the head was rewritten
    anyway);
  - the chat has been idle longer than `cache_ttl_secs`, unless it is on a
    server the user runs that re-reads slowly: that cache has no time limit;
  - the chat is a new branch or moved to another card.

  Adding a group costs exactly one miss, so **where a miss is costly none is
  added** (`provider/cache_cost.rs`, more than about 5 seconds or 2 cents).
  The cost is measured per model from what replies report: how fast new prompt
  tokens are read (llama-server's `timings.prompt_ms`, else the time to the
  first token) and how much stayed cached the last time the list changed.
  Until then a self-hosted server is assumed to read 500 tokens a second and
  a hosted one 10,000. In that case `load_tool_group` returns the group's
  definitions as its result, at the end of the prompt, and the model calls
  them through `use_tool`, which is always listed while gating is on. The
  engine turns the call into the real one as soon as it is parsed, and back
  only in the request, so the history matches what the server has cached. The
  group joins the list at the next cold moment. If the decision model is unreachable,
  a chat with no recorded set gets every tool and records nothing, so the first
  real decision never shrinks a warm prefix.

## What still breaks it (known)

- **Compaction** rewrites the memory block and moves the live tail's start —
  unavoidable, and the reason compaction counts as a cold moment. Its notes
  are written outside the prompt (`agent/exchange_notes.rs`), and the task
  plan's reminder is a footer stored on a tool result (`plan/`), so neither
  changes a byte already sent.
- **Masking** of old tool results between turns (`ContextBuilder`,
  `masked_through_rowid`) rewrites the history from its first newly masked
  result on, and the server reads everything after that again. The floor
  moves only when the verbatim tail reaches 70% of the live-tail budget,
  and then far enough to leave 35% (`MASK_ADVANCE_TARGET`), so moves are
  rare and each one buys many turns. (It used to move only to the reserve
  floor, leaving the tail just under the budget, so it moved again a turn
  or two later.) The checkpoint's mid-turn mask (`mask_live_turn`) and the
  context-reserve shrink (`shrink_live_turn`) cost one re-read each in the
  same way.
- **A server that caches by exact token prefix keeps only a few resume
  points.** project-maya's NemoChonk resumes from the end of a recent
  prompt (each call reuses the previous prompt less one token) and keeps a
  small number of them, least recently used first, with no resume point at
  the end of the system prompt and tools. So any rewrite before the newest
  resume point (a mask move, a tool-group load) reads from token 0. Only
  the server can add a resume point after the head; no request field asks
  for one.

What used to break it and no longer does:

- The **wrap-up** reply (the context valve) withdrew every tool and reset
  the effort. It now keeps both and sends `tool_choice: none`
  (`SamplingParams::no_tool_calls`); a call made anyway is dropped
  (`wrapup_persist_shape`). Only the pre-flight valve, which has no room
  left for the schemas, still withdraws them.
- **`request_more_steps`** joined the tool list at the turn's first
  checkpoint, so the next turn's first call had a shorter list than the
  previous call and missed the whole prompt. It is now offered from the
  first step of every turn (not in cartridge runs, which have no
  checkpoint).

Still open: a delegate with an answer schema ends with a request that adds
`response_format` and drops the tools (`finalize_structured`), one full
miss per such delegate; the user changing the thinking level between turns
is a miss on servers that render the effort first; and a tool group loaded
mid-chat where a miss is cheap still costs one of the whole prompt.

## Measuring it

Every model call's usage is a row of `llm_usage`, and a session's
`metadata.usage[]` lists its last 100 with `prompt_tokens`, `completion_tokens` and, when the provider
reported them:

| field | Anthropic | OpenAI-compatible | llama-server |
|---|---|---|---|
| `cache_read_tokens` | `cache_read_input_tokens` | `prompt_tokens_details.cached_tokens` | same, else `timings.cache_n` |
| `cache_creation_tokens` | `cache_creation_input_tokens` | — | — |

`prompt_tokens` includes the cached tokens on every provider (Anthropic's
`input_tokens` is normalized to include them), so the hit rate of a call is
`cache_read_tokens / prompt_tokens`. A missing key means "not reported", not
zero. A healthy chat shows a high ratio on every call after the first, with
single dips where a tool group was added or a cold moment re-decided the set.
