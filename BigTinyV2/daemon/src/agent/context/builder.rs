use serde_json::{json, Value};
use sqlx::SqlitePool;

use crate::agent::compaction::{
    apply_tool_mask, content_mask_in_place, emergency_trim, find_reserve_floor_rowid_budgeted,
    live_tail_budget, render_memory_block, stored_content_as_text, tool_mask_in_place,
};
use crate::agent::tokens::count_messages_tokens;
use crate::config::TokenManagementConfig;
use crate::provider::reasoning_echo;

use crate::storage::messages;
use crate::storage::sessions;

pub const BASE_PERSONA: &str =
    "You are a helpful, precise AI assistant. Respond concisely and accurately.";

const EMERGENCY_TRIM_RATIO: f64 = 0.9;

/// Longest `[Original request]` anchor once the first message has been folded
/// into memory (about 2,000 tokens).
const ANCHOR_MAX_CHARS: usize = 8_000;

/// `text` cut to about `max` characters: its head and tail, with a marker
/// where the middle was. Cut on character boundaries.
fn elide_middle(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        return text.to_string();
    }
    let keep = max / 2;
    let head: String = text.chars().take(keep).collect();
    let tail: String = text.chars().skip(count - keep).collect();
    format!(
        "{head}\n[… {} characters omitted; the full request was folded into memory …]\n{tail}",
        count - 2 * keep
    )
}

/// Assembles the full message context for one LLM turn.
pub struct ContextBuilder {
    pool: SqlitePool,
    pub config: TokenManagementConfig,
    reserve_exchanges: i32,
    /// Memory is off for the turn being saved (`MessageRow::no_learn`).
    pub no_learn: bool,
    /// Sessions holding something from Google (`crate::google`): there, what
    /// is not the user's own message is never learned from.
    pub no_learn_replies: Option<std::sync::Arc<dashmap::DashSet<String>>>,
}

impl ContextBuilder {
    pub fn new(pool: SqlitePool, config: TokenManagementConfig, reserve_exchanges: i32) -> Self {
        Self {
            pool,
            config,
            reserve_exchanges,
            no_learn: false,
            no_learn_replies: None,
        }
    }

    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    pub fn config(&self) -> &TokenManagementConfig {
        &self.config
    }

    /// Build the full context for an LLM call.
    ///
    /// `ap_hints` is a **per-turn** Adaptive-Pathway hint block (returned by the
    /// `decide` tool at turn start). It is deliberately injected into the
    /// live-tail/new-message region — right before the new user message that
    /// changes every turn anyway — NOT into the stable head (layers 1-5) or the
    /// sorted tool-hints layer. Inserting it into the head would change the
    /// shared prompt prefix turn-over-turn and defeat llama-server/OpenAI KV
    /// prefix caching every turn (the head must stay byte-identical; see
    /// `build_messages_is_byte_identical_across_repeat_calls_with_identical_input`).
    /// `None` (or an empty block) produces **zero** delta to the prompt, so a
    /// disabled/unreachable AP — or a turn where it returned nothing — leaves
    /// the cached prefix untouched.
    #[allow(clippy::too_many_arguments)]
    pub async fn build_messages(
        &self,
        session_id: &str,
        new_message: &str,
        persona_override: Option<&str>,
        images: Option<&[serde_json::Value]>,
        max_context_tokens_override: Option<i32>,
        chat_dir: Option<&str>,
        cwd: Option<&str>,
        workspace_snapshot: Option<&str>,
        ap_hints: Option<&str>,
        retrieved: Option<&str>,
        thought_seed: Option<&str>,
    ) -> Result<Vec<Value>, String> {
        self.build_messages_for(
            None,
            session_id,
            new_message,
            persona_override,
            images,
            max_context_tokens_override,
            chat_dir,
            cwd,
            workspace_snapshot,
            ap_hints,
            retrieved,
            thought_seed,
        )
        .await
    }

    /// [`Self::build_messages`] for a known `(provider id, model)`: the
    /// replies that model wrote carry their reasoning (`reasoning_echo`).
    #[allow(clippy::too_many_arguments)]
    pub async fn build_messages_for(
        &self,
        target: Option<(&str, &str)>,
        session_id: &str,
        new_message: &str,
        persona_override: Option<&str>,
        images: Option<&[serde_json::Value]>,
        max_context_tokens_override: Option<i32>,
        chat_dir: Option<&str>,
        cwd: Option<&str>,
        // Pre-rendered listing of `cwd` (see `workspace_snapshot`). Passed in
        // rather than built here because it must be cached per working
        // directory: this head is kept byte-identical across turns for
        // prefix-cache hits, so a rescan per turn would churn the prefix
        // every time a file in the folder changed.
        workspace_snapshot: Option<&str>,
        ap_hints: Option<&str>,
        retrieved: Option<&str>,
        thought_seed: Option<&str>,
    ) -> Result<Vec<Value>, String> {
        let session = sessions::get_session(&self.pool, session_id)
            .await
            .map_err(|e| format!("Failed to fetch session: {}", e))?
            .ok_or_else(|| format!("Session {} not found", session_id))?;

        let compacted_through = session.compacted_through_rowid;
        let memory_slots: Option<Value> = session
            .memory_slots
            .as_ref()
            .and_then(|s| serde_json::from_str(s).ok());

        let mut messages: Vec<Value> = Vec::new();

        // Layer 1: Base persona
        messages.push(json!({
            "role": "system",
            "content": BASE_PERSONA
        }));

        // Layer 2: Session override
        if let Some(persona) = persona_override {
            messages.push(json!({
                "role": "system",
                "content": persona
            }));
        }

        // Layer 2.5: Writable directory hint
        let mut writable_dirs = Vec::new();
        if let Some(d) = chat_dir {
            writable_dirs.push(d);
        }
        if let Some(d) = cwd {
            if Some(d) != chat_dir && !writable_dirs.contains(&d) {
                writable_dirs.push(d);
            }
        }
        if !writable_dirs.is_empty() {
            let where_str = if writable_dirs.len() == 1 {
                writable_dirs[0].to_string()
            } else {
                writable_dirs.join(" or ")
            };
            // `cwd` is named separately as *the* default rather than being
            // listed as one of several equal roots. The model's problem was
            // never that it lacked a list of permitted paths — it was not
            // knowing which one a bare relative path or a `.` would land in,
            // so it probed for one.
            let default_hint = match cwd {
                Some(d) => format!(" Unqualified and relative paths resolve against {d}."),
                None => String::new(),
            };
            messages.push(json!({
                "role": "system",
                "content": format!(
                    "Your file tools (read/write/edit/list) are scoped to {where_str}.{default_hint} \
                     Any files the user attached to this chat live there too — use that \
                     path directly instead of searching for one."
                )
            }));
        }

        // Layer 2.6: what is actually in the working directory.
        //
        // Costs a few hundred tokens once per working-directory change and
        // saves a round of orientation tool calls at the start of every task
        // in a new folder — see `workspace_snapshot`'s module docs for the
        // failure this replaces.
        if let Some(snapshot) = workspace_snapshot {
            if !snapshot.trim().is_empty() {
                messages.push(json!({
                    "role": "system",
                    "content": snapshot
                }));
            }
        }

        // Layer 4: Anchor the first user message
        //
        // (Layer 3 — a prose restatement of every active tool's name and
        // description, "You have access to the following MCP tools: …" —
        // was removed. The real `tools` array sent alongside these messages
        // already carries that information in the structured form the chat
        // template renders; duplicating it here meant a model read every
        // tool description twice, once correctly and once as truncated
        // imperative prose. Observed cause of a Qwen3.6/llama-server session
        // reciting tool docstrings back verbatim instead of answering: with
        // ~40 registered tools this block ran to dozens of lines of
        // "MANDATORY", "You MUST call this" (adaptive-pathway's docstrings,
        // since trimmed — see `plugins/adaptive-pathway`), each truncated
        // mid-word at 120 characters.)
        let first_user_row = messages::get_first_user_message(&self.pool, session_id)
            .await
            .map_err(|e| format!("Failed to fetch first message: {}", e))?;

        let mut last_seen_sections: std::collections::HashMap<MemorySectionKind, String> =
            std::collections::HashMap::new();
        // Until compaction folds it, the first message stays an ordinary user
        // message at the start of the live tail (Layer 5.5), where the turn
        // that sent it had it. Moving it into the head on the second turn made
        // the two prompts differ right after the head, so every chat re-read
        // its whole first turn, tool output included.
        let folded_first = first_user_row
            .as_ref()
            .filter(|row| row.rowid <= compacted_through);
        if let Some(row) = folded_first {
            // If Turn 0 had a recalled memory block persisted on `first_user_row`,
            // keep it anchored right before `[Original request]` inside the
            // stable head so Turn 1+ retain it without re-injecting it in the tail.
            if let Some(mb) = row.memory_block.as_deref().filter(|b| !b.trim().is_empty()) {
                messages.push(json!({
                    "role": "system",
                    "content": mb
                }));
                record_memory_sections(mb, &mut last_seen_sections);
            }
            // A first message with image attachments stores `content` as a
            // blocks JSON array full of base64 payloads — inlining it here
            // would put megabytes of base64 into the permanent system head
            // of EVERY turn. Collapse non-text blocks to a placeholder.
            let text = stored_content_as_text(
                row.content.as_deref().unwrap_or(""),
                row.content_format.as_deref(),
            );
            // The message itself has been folded into memory, so the anchor
            // is a reminder, not the only copy: keep its head and tail. Kept
            // whole, a chat that opened with a very large paste carried it in
            // every prompt forever, out of compaction's reach, and on a small
            // window could never fit again.
            // Of a prompt an app wrapped the request in, only the request.
            let text = match crate::agent::user_text::tag_of(session.metadata.as_deref()) {
                Some(tag) => crate::agent::user_text::own_words(&text, &tag),
                None => &text,
            };
            let text = elide_middle(text, ANCHOR_MAX_CHARS);
            messages.push(json!({
                "role": "system",
                "content": format!("[Original request]\n{text}")
            }));
        }

        // Layer 5: Consolidated memory from prior compaction
        if let Some(block) = render_memory_block(memory_slots.as_ref()) {
            messages.push(json!({
                "role": "system",
                "content": block
            }));
        }

        // Layer 6: Live tail (messages after compacted_through), Tier-1 masked
        let mut live_rows =
            messages::get_messages_after_rowid(&self.pool, session_id, compacted_through)
                .await
                .map_err(|e| format!("Failed to fetch live messages: {}", e))?;

        // Remove system messages
        live_rows.retain(|r| r.role != "system");

        // The first user message is kept out of the budgeting below (it is
        // never masked or trimmed; the rest of the chat is about it) and
        // emitted ahead of the rest of the tail. Anything stored before it (a
        // message posted into the chat outside a turn) stays before it.
        let mut opening_rows: Vec<crate::storage::messages::MessageRow> = Vec::new();
        if let Some(fur) = first_user_row
            .as_ref()
            .filter(|r| r.rowid > compacted_through)
        {
            let rest = live_rows
                .iter()
                .position(|r| r.rowid > fur.rowid)
                .unwrap_or(live_rows.len());
            opening_rows = live_rows.drain(..rest).collect();
        }

        let live_messages: Vec<Value> = live_rows
            .iter()
            .map(|row| {
                let mut msg = row_to_message(row);
                attach_reasoning(&mut msg, row, target);
                msg
            })
            .collect();

        // Budgeted by the live-tail cap, which is exactly the question this
        // floor answers: how much trailing history is allowed to stay
        // verbatim. Unbudgeted, a session of three or fewer user turns
        // reserved *everything*, so the mask and trim calls below were
        // guaranteed no-ops no matter how far over the window it was.
        // Derived from the session's real window, not the flat configured
        // constant — see `LIVE_TAIL_WINDOW_SHARE`.
        let live_tail_budget = live_tail_budget(&self.config, max_context_tokens_override);
        let reserve_floor = find_reserve_floor_rowid_budgeted(
            &live_messages,
            self.reserve_exchanges,
            live_tail_budget,
        );
        // Where the mask moves to when it moves: far enough that the tail
        // left verbatim is well under the watermark, so the next move is
        // many turns away. Every move rewrites the history from its first
        // newly masked result on, which a prefix cache has to read again.
        let advance_floor = reserve_floor.max(find_reserve_floor_rowid_budgeted(
            &live_messages,
            self.reserve_exchanges,
            mask_advance_budget(live_tail_budget),
        ));
        let parsed_meta = session
            .metadata
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok());
        let prev_budget = parsed_meta
            .as_ref()
            .and_then(|m| m.get(META_MASKED_THROUGH_BUDGET)?.as_i64())
            .unwrap_or(0) as i32;
        // If the session moved to a significantly larger context window (e.g.
        // from a small local model to a cloud model), drop the old mask floor
        // so the larger window gets full unmasked history again.
        let window_grew = prev_budget > 0 && live_tail_budget > prev_budget.saturating_mul(2);
        let prev_masked = if window_grew {
            0
        } else {
            parsed_meta
                .as_ref()
                .and_then(|m| m.get(META_MASKED_THROUGH_ROWID)?.as_i64())
                .unwrap_or(0)
        };
        // Apply the currently latched floor first so we measure the real
        // token size of the live tail before deciding whether to advance.
        // A floor of 0 masks nothing (rowids start at 1), so it is skipped.
        let mut live_messages = live_messages;
        if prev_masked > 0 {
            tool_mask_in_place(&mut live_messages, prev_masked, &self.config);
            content_mask_in_place(&mut live_messages, prev_masked, &self.config);
        }
        let mut live_tokens = self.count_tokens(&live_messages);
        let mask_floor =
            choose_mask_floor(prev_masked, advance_floor, live_tokens, live_tail_budget);
        let latch = if mask_floor > prev_masked {
            tool_mask_in_place(&mut live_messages, mask_floor, &self.config);
            content_mask_in_place(&mut live_messages, mask_floor, &self.config);
            live_tokens = self.count_tokens(&live_messages);
            true
        } else {
            // The window grew and the floor stays at 0: nothing to mask, only
            // the stale latch to clear.
            window_grew
        };
        if latch {
            if let Err(e) = sessions::update_metadata_with(&self.pool, session_id, |mut meta| {
                if let Some(obj) = meta.as_object_mut() {
                    if mask_floor == 0 {
                        obj.remove(META_MASKED_THROUGH_ROWID);
                        obj.remove(META_MASKED_THROUGH_BUDGET);
                    } else {
                        obj.insert(META_MASKED_THROUGH_ROWID.to_string(), json!(mask_floor));
                        obj.insert(
                            META_MASKED_THROUGH_BUDGET.to_string(),
                            json!(live_tail_budget),
                        );
                    }
                }
                meta
            })
            .await
            {
                tracing::debug!(session_id, "failed to latch masked_through_rowid: {e}");
            }
        }
        let live_messages = self.enforce_live_tail_budget(
            live_messages,
            live_tokens,
            reserve_floor,
            live_tail_budget,
        );

        // Layer 5.5: the opening of the chat, exactly as the first turn sent
        // it. Part of `head` from here on, so the emergency valve below cannot
        // drop the request everything else is about. Its images are sent again
        // too (the first turn's prompt had them) until the mask passes it;
        // from then on they are a placeholder, like the anchor's.
        for row in &opening_rows {
            if let Some(mb) = row.memory_block.as_deref().filter(|b| !b.trim().is_empty()) {
                messages.push(json!({ "role": "system", "content": mb }));
                record_memory_sections(mb, &mut last_seen_sections);
            }
            let mut msg = row_to_message(row);
            if mask_floor > row.rowid && msg.get("content").is_some_and(Value::is_array) {
                msg["content"] = json!(stored_content_as_text(
                    row.content.as_deref().unwrap_or(""),
                    row.content_format.as_deref(),
                ));
                crate::agent::tokens::clear_token_hint(&mut msg);
            }
            messages.push(msg);
        }

        // Re-emit each stored memory block (Adaptive Pathway + Memorabilia
        // recall) as a `system` message right before the user message it was
        // injected with, exactly where it sat on that turn. Keeping it in
        // place, rather than replacing it with this turn's block, is what
        // keeps the prompt prefix byte-identical turn over turn
        // (prompt_determinism.md). After masking and budgeting, so a trimmed
        // message takes its block with it.
        let blocks: std::collections::HashMap<&str, &str> = live_rows
            .iter()
            .filter_map(|r| Some((r.id.as_str(), r.memory_block.as_deref()?)))
            .filter(|(_, b)| !b.trim().is_empty())
            .collect();
        let live_messages: Vec<Value> = if blocks.is_empty() {
            live_messages
        } else {
            let mut out = Vec::with_capacity(live_messages.len() + blocks.len());
            for m in live_messages {
                if let Some(block) = m.get("id").and_then(|v| v.as_str()).and_then(|id| blocks.get(id)) {
                    out.push(json!({"role": "system", "content": block}));
                    record_memory_sections(block, &mut last_seen_sections);
                }
                out.push(m);
            }
            out
        };

        // Computed from the FINAL live messages (post-masking, post-budget),
        // not the raw rows: the emergency valve below compares this against
        // the cap, and the pre-masking sum could trip the destructive trim
        // when the tail was already under budget.
        let live_messages = merge_adjacent_assistant_text(live_messages);
        let live_token_sum: i32 = count_messages_tokens(&live_messages);

        let head = messages.clone();
        messages.extend(live_messages);

        // Layer 7 (tail-region): behavioral-memory recall block. Placed
        // immediately before the new user message — inside the region that
        // changes every turn regardless — so the shared prefix (head + live
        // tail up to here) stays byte-identical for prompt-prefix caching.
        // Injected verbatim: the engine's `antisycophancy::render_block`
        // already emits its own `[Working assumptions about you]` /
        // `[Worth testing this turn]` / `[Where I'm unsure]` /
        // `[Check yourself]` headers and closing footer. This used to wrap
        // it in a second `[Adaptive Pathway hints]` header, which both named
        // a retired subsystem and gave the block two nested labels.
        // Tokens of the injected tail blocks are counted so the emergency
        // valve below doesn't undercount the real prompt by their size.
        //
        // Delta rule: when this turn's block is the same as the last one the
        // live tail already carries, nothing new is injected -- the earlier
        // copy is still in the prompt. A new block is stored on the new user
        // message (`_memory_block`, persisted by `save_messages`) so later
        // turns re-emit it in this same position.
        let mut tail_extra_tokens: i32 = 0;
        let mut new_memory_block: Option<String> = None;
        if let Some(hints) = ap_hints {
            if let Some(delta) = diff_memory_block(hints, &last_seen_sections) {
                let block = json!({
                    "role": "system",
                    "content": delta
                });
                tail_extra_tokens += count_messages_tokens(std::slice::from_ref(&block));
                messages.push(block);
                new_memory_block = Some(delta);
            }
        }

        // Layer 7.5 (tail-region): pre-flight memory recall. Injected in the
        // tail — immediately before the new user message, like AP hints — so
        // the stable head + live tail stay byte-identical for prompt-prefix
        // caching. `None` (preflight disabled, no recall intent, or no match)
        // produces zero delta. The block is a `role: "system"` message, which
        // `save_messages` never persists and the transcript never renders.
        if let Some(retrieved) = retrieved {
            if !retrieved.trim().is_empty() {
                let block = json!({
                    "role": "system",
                    "content": retrieved
                });
                tail_extra_tokens += count_messages_tokens(std::slice::from_ref(&block));
                messages.push(block);
            }
        }

        // Append new user message
        if let Some(imgs) = images {
            let mut blocks: Vec<Value> = vec![json!({
                "type": "text",
                "text": new_message
            })];
            blocks.extend(imgs.iter().map(normalize_image_block));
            messages.push(json!({
                "role": "user",
                "content": blocks
            }));
        } else {
            messages.push(json!({
                "role": "user",
                "content": new_message
            }));
        }
        if let Some(block) = new_memory_block {
            if let Some(obj) = messages.last_mut().and_then(|m| m.as_object_mut()) {
                // `_`-prefixed: stored by `save_messages`, stripped from the
                // wire by `provider::wire::sanitize_for_wire`.
                obj.insert("_memory_block".to_string(), json!(block));
            }
        }

        // Layer 8 (tail-region): thought-seeded episodic recall, appended
        // AFTER the new user message as a trailing partial `assistant` turn
        // -- a structurally different insertion point from `ap_hints`/
        // `retrieved` above (which land BEFORE the user message as
        // system-role blocks). Only ever populated when the caller has
        // already confirmed the active provider/model combination honors a
        // trailing assistant-role prefill (`Provider::supports_assistant_prefill`
        // + `reasoning_models::supports_reasoning` -- see
        // `AgentLoop::pathway_recall`); this function doesn't know or care
        // why, it just appends what it's given. `None`/empty produces zero
        // delta, same contract as `ap_hints`/`retrieved`. Mutually exclusive
        // with the `retrieved` system block in practice (the caller picks
        // one path per turn), but nothing here enforces that -- it's a
        // caller-side policy, not a structural one.
        let mut seeded = false;
        if let Some(seed) = thought_seed {
            if !seed.trim().is_empty() {
                messages.push(json!({
                    "role": "assistant",
                    "content": format!("<think>\n{seed}\n")
                }));
                seeded = true;
            }
        }

        // The tail region the emergency-trim rebuild below must preserve
        // verbatim: the new user message, plus the thought-seed turn if one
        // was appended.
        let tail_start = if seeded { 2 } else { 1 };
        let tail_messages: Vec<Value> = messages[messages.len() - tail_start..].to_vec();

        // Emergency valve check
        let max_context_tokens =
            max_context_tokens_override.unwrap_or(self.config.max_context_tokens);
        let emergency_cap = (max_context_tokens as f64 * EMERGENCY_TRIM_RATIO) as i32;

        let system_tokens = count_messages_tokens(&head);
        let new_msg_tokens = count_messages_tokens(&tail_messages);
        let total_tokens = live_token_sum + system_tokens + new_msg_tokens + tail_extra_tokens;

        if total_tokens > emergency_cap {
            let target = (max_context_tokens as f64 * self.config.compaction_target_ratio) as i32;
            let live_messages = &messages[head.len()..messages.len() - tail_start];
            let trimmed_live = emergency_trim(live_messages, reserve_floor, target);
            messages = [head, trimmed_live, tail_messages].concat();
        }

        Ok(messages)
    }

    /// Count tokens for a set of messages.
    pub fn count_tokens(&self, messages: &[Value]) -> i32 {
        count_messages_tokens(messages)
    }

    /// Persist new messages (those without a DB `id`) to the database.
    ///
    /// Takes `&mut` and writes the generated `id` back onto each message it
    /// persists. Without this, the in-memory turn's `messages` vec never
    /// gained an `id`, so every subsequent call in the same turn (this is
    /// called after nearly every step) saw the *same* already-saved
    /// messages as new again, re-inserting them under fresh UUIDs each
    /// time — quadratic duplicate growth per turn.
    pub async fn save_messages(
        &self,
        session_id: &str,
        message_dicts: &mut [Value],
    ) -> Result<(), String> {
        use crate::storage::messages::MessageRow;

        let replies_stay = self
            .no_learn_replies
            .as_ref()
            .is_some_and(|s| s.contains(session_id));
        let mut rows = Vec::new();
        let mut ids: Vec<(usize, String, i32)> = Vec::new();
        for (idx, msg) in message_dicts.iter().enumerate() {
            // Skip system messages, ephemeral control notices, and already-persisted messages
            if msg.get("role").and_then(|r| r.as_str()) == Some("system") {
                continue;
            }
            if msg.get("_ephemeral").and_then(|v| v.as_bool()) == Some(true) {
                continue;
            }
            if msg.get("id").is_some() {
                continue;
            }

            let id = uuid::Uuid::new_v4().to_string();
            let role = msg.get("role").and_then(|r| r.as_str()).unwrap_or("");

            let (content, content_format) = if let Some(c) = msg.get("content") {
                if c.is_array() {
                    (
                        Some(serde_json::to_string(c).unwrap_or_default()),
                        Some("blocks".to_string()),
                    )
                } else if let Some(s) = c.as_str() {
                    // A visualization result's model copy is a stub; the row
                    // keeps the figure for the chat to render (`viz_view`).
                    let stored = msg
                        .get("_stored_content")
                        .and_then(|v| v.as_str())
                        .unwrap_or(s);
                    (Some(stored.to_string()), Some("text".to_string()))
                } else {
                    (None, Some("text".to_string()))
                }
            } else {
                (None, Some("text".to_string()))
            };

            let tool_calls = msg
                .get("tool_calls")
                .and_then(|tc| serde_json::to_string(tc).ok());

            let tool_call_id = msg
                .get("tool_call_id")
                .and_then(|tcid| tcid.as_str())
                .map(|s| s.to_string());

            let token_count = count_messages_tokens(std::slice::from_ref(msg));
            ids.push((idx, id.clone(), token_count));
            // The row's count leaves the echoed reasoning out: whether it is
            // sent depends on the model a later turn uses (`attach_reasoning`
            // adds it back).
            let blocks = msg.get(reasoning_echo::KEY);
            let row_tokens = token_count - blocks.map_or(0, reasoning_echo::estimated_tokens);
            // Per-turn bookkeeping the loop attaches to an assistant message
            // (see `agent::loop_::annotate_assistant`). `_`-prefixed, so it
            // never reaches a provider.
            let private = |key: &str| {
                msg.get(key)
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            };

            rows.push(MessageRow {
                rowid: 0,
                id,
                session_id: session_id.to_string(),
                role: role.to_string(),
                content,
                tool_calls,
                tool_call_id,
                token_count: Some(row_tokens),
                content_format,
                created_at: None,
                reasoning: private("_reasoning"),
                provider_id: private("_provider_id"),
                model: private("_model"),
                memory_block: private("_memory_block"),
                memory_trace: private("_memory_trace"),
                reasoning_blocks: blocks.and_then(|b| serde_json::to_string(b).ok()),
                tool_failed: msg.get("_tool_failed").and_then(Value::as_bool),
                no_learn: self.no_learn
                    || (replies_stay && (role != "user" || msg.get("_from_tool").is_some())),
            });
        }

        if !rows.is_empty() {
            // Claim the generated ids on the in-memory messages BEFORE the
            // insert. If this save is ever re-run later in the turn (it is,
            // after nearly every step), the dedupe in
            // `storage::messages::save_messages` skips ids that already
            // exist — so a transient DB failure can't make the next save
            // re-generate fresh UUIDs for the *same* content and duplicate
            // transcript rows. The claim tokens are reverted on failure
            // below, so a message that never reached the DB isn't silently
            // skipped forever. (Each storage save is atomic, so on error
            // nothing was committed and reverting is always safe.)
            // The count is stamped too: every later budget check in the turn
            // would otherwise re-encode these messages (tool results up to
            // 100 KB) on every step. It is the value `count_messages_tokens`
            // just produced, so reuse is exact.
            for (idx, id, tokens) in &ids {
                if let Some(obj) = message_dicts[*idx].as_object_mut() {
                    obj.insert("id".to_string(), Value::String(id.clone()));
                }
                crate::agent::tokens::stamp_token_hint(&mut message_dicts[*idx], *tokens);
            }
            if let Err(e) = messages::save_messages(&self.pool, session_id, &rows).await {
                for (idx, _, _) in &ids {
                    if let Some(obj) = message_dicts[*idx].as_object_mut() {
                        obj.remove("id");
                    }
                    crate::agent::tokens::clear_token_hint(&mut message_dicts[*idx]);
                }
                return Err(format!("Failed to save messages: {}", e));
            }
        }

        // Update session timestamp
        sessions::update_session(&self.pool, session_id)
            .await
            .map_err(|e| format!("Failed to update session: {}", e))?;

        Ok(())
    }

    /// Per-turn budget check for the live tail.
    fn enforce_live_tail_budget(
        &self,
        live_messages: Vec<Value>,
        live_tokens: i32,
        reserve_floor: i64,
        budget: i32,
    ) -> Vec<Value> {
        if live_tokens <= budget {
            return live_messages;
        }
        let live_messages = live_messages.as_slice();

        // Phase A: collapse tool messages to bare markers
        let zero_mask_cfg = TokenManagementConfig {
            tool_mask_head: 0,
            tool_mask_tail: 0,
            ..self.config.clone()
        };
        let masked = apply_tool_mask(live_messages, reserve_floor, &zero_mask_cfg);
        if self.count_tokens(&masked) <= budget {
            return masked;
        }

        // Phase B: drop whole eligible exchanges
        emergency_trim(live_messages, reserve_floor, budget)
    }
}

/// Session metadata key latching the highest rowid that Tier-1 masking has
/// reached. Holding this watermark steady while the live tail sits below
/// `MASK_ADVANCE_WATERMARK` of `live_tail_budget` keeps the KV prefix cache
/// byte-identical across turns instead of shifting the mask boundary forward
/// by one exchange on every turn.
pub(crate) const META_MASKED_THROUGH_ROWID: &str = "masked_through_rowid";
pub(crate) const META_MASKED_THROUGH_BUDGET: &str = "masked_through_budget";
const MASK_ADVANCE_WATERMARK: f64 = 0.70;
/// The share of the live-tail budget left verbatim after the mask moves.
///
/// Well below the watermark on purpose. Moving the mask only as far as the
/// reserve floor left the tail just under the budget, so it crossed the
/// watermark again a turn or two later and the mask moved again: each move
/// rewrites the history from its first newly masked result on, and a server
/// that caches by exact token prefix then reads all of it again. Moving it
/// this far makes the moves rare and each one count.
const MASK_ADVANCE_TARGET: f64 = 0.35;

/// The token budget the advanced mask floor leaves verbatim.
pub(crate) fn mask_advance_budget(live_tail_budget: i32) -> i32 {
    ((live_tail_budget.max(0) as f64) * MASK_ADVANCE_TARGET) as i32
}

/// Choose the rowid cutoff for Tier-1 masking this turn.
///
/// - Never moves backward below `prev_masked` (once masked, stays masked so the
///   prefix does not churn back and forth when window sizes or budgets shift).
/// - Advances to `reserve_floor` (the caller passes the floor that leaves
///   [`MASK_ADVANCE_TARGET`] of the budget verbatim) only once the unmasked
///   live tail reaches 70% of `live_tail_budget`.
pub(crate) fn choose_mask_floor(
    prev_masked: i64,
    reserve_floor: i64,
    live_tokens: i32,
    live_tail_budget: i32,
) -> i64 {
    let watermark = (live_tail_budget.max(0) as f64 * MASK_ADVANCE_WATERMARK) as i32;
    if live_tail_budget > 0 && live_tokens >= watermark {
        prev_masked.max(reserve_floor)
    } else {
        prev_masked
    }
}

/// Normalize one inbound image block into the OpenAI content-part shape every
/// downstream consumer already assumes (`{"type":"image_url","image_url":{"url":
/// "data:<mime>;base64,<data>"}}` — the shape compaction's block collapse and
/// the anchor placeholder both match on).
///
/// Kitty sends images to `/send` as `{"data":"<raw base64>","mime_type":"<mime>"}`
/// (see `src-tauri/.../bigtiny/stream.rs`) — a compact wire shape with **no
/// `type` key**. Appending that verbatim to a `content` array is what makes a
/// strict OpenAI-compatible endpoint (e.g. DashScope/Qwen) 400 with "if content
/// is list. item must be dict and key[type] should in dict", and it only bit
/// the *first* turn because every later turn rebuilt content from the stored
/// (already-normalized) blocks. A block that already carries a `type` (an
/// already-normalized `image_url`, or any future shape) is passed through
/// untouched.
fn normalize_image_block(block: &Value) -> Value {
    if block.get("type").is_some() {
        return block.clone();
    }
    match (
        block.get("data").and_then(|v| v.as_str()),
        block.get("mime_type").and_then(|v| v.as_str()),
    ) {
        (Some(data), mime) => {
            let mime = mime.unwrap_or("image/png");
            json!({
                "type": "image_url",
                "image_url": { "url": format!("data:{mime};base64,{data}") }
            })
        }
        // Unrecognized shape: leave it as-is rather than dropping the user's
        // attachment silently — a provider error is at least visible.
        _ => block.clone(),
    }
}

/// Strip a trailing thought-seed prefill off `messages`, returning it.
///
/// `build_messages` appends the `thought_seed` as a trailing `assistant`
/// message (an ephemeral `<think>` prefill for the provider's eyes only —
/// see Layer 8 above). It is NOT transcript content: persisted, the literal
/// `<think>` seed lands in saved chats, and the next turn's request would
/// carry two adjacent assistant messages (a 400 on Anthropic). The caller
/// (`agent::loop_::run_inner`) strips it before the first `save_messages`
/// and hands it to the tool loop separately, which appends it to the
/// outgoing provider request only.
///
/// Matches on the exact shape `build_messages` produces — a trailing
/// `assistant` message with no DB `id` whose content is a `<think>` block —
/// so a genuinely persisted trailing assistant message is never touched.
pub fn strip_trailing_thought_seed(messages: &mut Vec<Value>) -> Option<Value> {
    let is_seed = messages.last().is_some_and(|m| {
        m.get("role").and_then(|r| r.as_str()) == Some("assistant")
            && m.get("id").is_none()
            && m.get("content")
                .and_then(|c| c.as_str())
                .is_some_and(|c| c.starts_with("<think>\n"))
    });
    if is_seed {
        messages.pop()
    } else {
        None
    }
}

/// Convert a DB row to a message Value.
/// Join back-to-back assistant messages that are plain text (no tool calls)
/// into one. Ordinary turns never produce them, but work that posts into a
/// chat outside a turn does (a cartridge run's deliverable), and some
/// providers reject two assistant messages in a row.
/// Deterministic, so the prompt prefix stays byte-identical turn over turn.
fn merge_adjacent_assistant_text(messages: Vec<Value>) -> Vec<Value> {
    let plain = |m: &Value| {
        m.get("role").and_then(Value::as_str) == Some("assistant")
            && m.get("tool_calls").is_none()
            && m.get("content").is_some_and(Value::is_string)
    };
    let mut out: Vec<Value> = Vec::with_capacity(messages.len());
    for m in messages {
        if plain(&m) {
            if let Some(prev) = out.last_mut().filter(|p| plain(p)) {
                let joined = format!(
                    "{}\n\n{}",
                    prev["content"].as_str().unwrap_or_default(),
                    m["content"].as_str().unwrap_or_default()
                );
                if let Some(obj) = prev.as_object_mut() {
                    obj.insert("content".into(), Value::String(joined));
                    // Two replies' reasoning cannot share one message.
                    obj.remove(reasoning_echo::KEY);
                    // The stored count was for the first message alone.
                    obj.remove(crate::agent::tokens::TOKEN_HINT_KEY);
                }
                continue;
            }
        }
        out.push(m);
    }
    out
}

/// Give a reply loaded from its row the reasoning it was stored with, when
/// `target` is the provider and model that wrote it.
fn attach_reasoning(
    msg: &mut Value,
    row: &crate::storage::messages::MessageRow,
    target: Option<(&str, &str)>,
) {
    let Some((provider, model)) = target else {
        return;
    };
    if row.role != "assistant"
        || row.provider_id.as_deref() != Some(provider)
        || row.model.as_deref() != Some(model)
    {
        return;
    }
    let Some(blocks) = row
        .reasoning_blocks
        .as_deref()
        .and_then(|b| serde_json::from_str::<Value>(b).ok())
        .filter(Value::is_array)
    else {
        return;
    };
    if let Some(t) = msg
        .get(crate::agent::tokens::TOKEN_HINT_KEY)
        .and_then(Value::as_i64)
    {
        crate::agent::tokens::stamp_token_hint(
            msg,
            t as i32 + reasoning_echo::estimated_tokens(&blocks),
        );
    }
    msg["_provider_id"] = json!(provider);
    msg["_model"] = json!(model);
    msg[reasoning_echo::KEY] = blocks;
}

fn row_to_message(row: &crate::storage::messages::MessageRow) -> Value {
    let mut msg = serde_json::Map::new();
    let mut viewed = false;
    msg.insert("id".to_string(), json!(row.id));
    msg.insert("rowid".to_string(), json!(row.rowid));
    msg.insert("role".to_string(), json!(row.role));

    if let Some(ref content) = row.content {
        if row.content_format.as_deref() == Some("blocks") {
            if let Ok(parsed) = serde_json::from_str(content) {
                msg.insert("content".to_string(), parsed);
            } else {
                msg.insert("content".to_string(), json!(content));
            }
        } else if row.role == "tool" {
            // The model's copy of a stored figure (`viz_view`).
            match crate::agent::viz_view::model_view(content) {
                Some(view) => {
                    msg.insert("content".to_string(), json!(view));
                    viewed = true;
                }
                None => {
                    msg.insert("content".to_string(), json!(content));
                }
            }
        } else {
            msg.insert("content".to_string(), json!(content));
        }
    }

    if let Some(ref tc) = row.tool_calls {
        if let Ok(parsed) = serde_json::from_str(tc) {
            msg.insert("tool_calls".to_string(), parsed);
        }
    }
    if let Some(ref tcid) = row.tool_call_id {
        msg.insert("tool_call_id".to_string(), json!(tcid));
    }

    // Carry the stored count forward. `save_messages` computed it with the
    // very same function this feeds, so it is what a recount would produce
    // rather than an estimate of it -- and reusing it avoids a full cl100k
    // encode of the whole transcript on every tool-loop iteration.
    //
    // Only stamped when the row actually has one: a row written before this
    // existed, or by a path that did not compute it, simply recounts.
    //
    // Not for a figure cut to its stub: a row saved before the cut counted
    // the whole payload, so its count would not describe the stub.
    if let Some(tokens) = row.token_count.filter(|t| *t > 0 && !viewed) {
        msg.insert(
            crate::agent::tokens::TOKEN_HINT_KEY.to_string(),
            json!(tokens),
        );
    }

    Value::Object(msg)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum MemorySectionKind {
    Pathway,
    Memorabilia,
    Counterpoint,
    Other,
}

fn classify_memory_section(text: &str) -> MemorySectionKind {
    let t = text.trim_start();
    if t.starts_with("## Relevant memory") {
        MemorySectionKind::Memorabilia
    } else if t.starts_with("[A documented counter-view]") {
        MemorySectionKind::Counterpoint
    } else if [
        "[Working assumptions about you]",
        "[In tension]",
        "[Worth challenging]",
        "[Fresh angle]",
        "[Worth testing this turn]",
        "[Where I'm unsure]",
        "[Check yourself]",
    ]
    .iter()
    .any(|h| t.starts_with(h))
    {
        MemorySectionKind::Pathway
    } else {
        MemorySectionKind::Other
    }
}

/// Split a combined tail memory block into independent top-level channels
/// (`Pathway`, `Memorabilia`, `Counterpoint`, `Other`) by top-level markers.
fn split_memory_sections(block: &str) -> Vec<(MemorySectionKind, String)> {
    let trimmed = block.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let mut cuts: Vec<usize> = vec![0];
    for needle in ["\n\n## Relevant memory", "\n\n[A documented counter-view]"] {
        let mut search_from = 0;
        while let Some(rel) = trimmed[search_from..].find(needle) {
            let cut = search_from + rel + 2; // step past "\n\n"
            if cut > 0 && cut < trimmed.len() && !cuts.contains(&cut) {
                cuts.push(cut);
            }
            search_from = cut;
        }
    }
    cuts.sort_unstable();
    let mut out = Vec::with_capacity(cuts.len());
    for (idx, &start) in cuts.iter().enumerate() {
        let end = cuts.get(idx + 1).copied().unwrap_or(trimmed.len());
        let part = trimmed[start..end].trim();
        if !part.is_empty() {
            out.push((classify_memory_section(part), part.to_string()));
        }
    }
    out
}

fn record_memory_sections(
    block: &str,
    seen: &mut std::collections::HashMap<MemorySectionKind, String>,
) {
    for (kind, text) in split_memory_sections(block) {
        seen.insert(kind, text);
    }
}

fn diff_memory_block(
    current: &str,
    seen: &std::collections::HashMap<MemorySectionKind, String>,
) -> Option<String> {
    let sections = split_memory_sections(current);
    if sections.is_empty() {
        return None;
    }
    let changed: Vec<String> = sections
        .into_iter()
        .filter(|(kind, text)| seen.get(kind).map(String::as_str) != Some(text.as_str()))
        .map(|(_, text)| text)
        .collect();
    if changed.is_empty() {
        None
    } else {
        Some(changed.join("\n\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mask_floor_stays_latched_below_watermark_and_never_moves_back() {
        // Below 70% of 1000 tokens -> hold previous latch.
        assert_eq!(choose_mask_floor(10, 25, 699, 1000), 10);
        // At 70% -> advance to reserve_floor.
        assert_eq!(choose_mask_floor(10, 25, 700, 1000), 25);
        // Even if reserve_floor moves backward (e.g. larger model window), never un-mask.
        assert_eq!(choose_mask_floor(25, 12, 950, 1000), 25);
        // Zero/empty budget stays latched.
        assert_eq!(choose_mask_floor(10, 25, 100, 0), 10);
    }

    /// The mask moves far enough that the next move is turns away: the tail
    /// it leaves verbatim fits the low target, not just the budget.
    #[test]
    fn the_mask_advances_past_the_reserve_floor_to_the_low_target() {
        let chunk = "word ".repeat(400);
        let mut rows = Vec::new();
        for i in 0..20 {
            let base = i * 3 + 1;
            rows.push(json!({"rowid": base, "role": "user", "content": format!("question {i}")}));
            rows.push(
                json!({"rowid": base + 1, "role": "assistant", "content": "", "tool_calls": []}),
            );
            rows.push(json!({"rowid": base + 2, "role": "tool", "content": chunk}));
        }
        let budget = 6000;
        let reserve = find_reserve_floor_rowid_budgeted(&rows, 10, budget);
        let advance = reserve.max(find_reserve_floor_rowid_budgeted(
            &rows,
            10,
            mask_advance_budget(budget),
        ));
        assert!(advance > reserve, "advance {advance} vs reserve {reserve}");
        let verbatim: i32 = rows
            .iter()
            .filter(|r| r["rowid"].as_i64().unwrap() >= advance)
            .map(crate::agent::tokens::count_message_tokens)
            .sum();
        assert!(
            verbatim <= mask_advance_budget(budget),
            "{verbatim} tokens left verbatim"
        );
        assert_eq!(mask_advance_budget(24_000), 8_400);
    }

    #[test]
    fn a_long_anchor_keeps_its_head_and_tail() {
        let text = format!("{}{}{}", "a".repeat(5000), "é".repeat(5000), "z".repeat(5000));
        let out = elide_middle(&text, 8000);
        assert!(out.starts_with(&"a".repeat(4000)));
        assert!(out.ends_with(&"z".repeat(4000)));
        assert!(out.contains("characters omitted"));
        assert_eq!(elide_middle("short", 8000), "short");
    }

    async fn test_pool() -> SqlitePool {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::query("PRAGMA foreign_keys = ON")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        pool
    }

    #[test]
    fn test_base_persona() {
        assert!(!BASE_PERSONA.is_empty());
    }

    /// An assistant message's reasoning and the provider/model that actually
    /// produced it are persisted from the loop's `_`-prefixed annotations,
    /// read back with the history, and never sent to a provider.
    #[tokio::test]
    async fn assistant_annotations_are_persisted_but_never_sent() {
        let pool = test_pool().await;
        sessions::create_session(&pool, "sess-1", "Test").await.unwrap();
        let builder = ContextBuilder::new(pool.clone(), TokenManagementConfig::default(), 2);
        let mut messages = vec![
            json!({"role": "user", "content": "why?"}),
            json!({
                "role": "assistant",
                "content": "because",
                "_reasoning": "thinking it through",
                "_provider_id": "prov-b",
                "_model": "model-b",
            }),
        ];
        builder.save_messages("sess-1", &mut messages).await.unwrap();

        let rows = messages::get_messages_by_session(&pool, "sess-1").await.unwrap();
        assert_eq!(rows[0].reasoning, None, "user rows carry none");
        assert_eq!(rows[1].reasoning.as_deref(), Some("thinking it through"));
        assert_eq!(rows[1].provider_id.as_deref(), Some("prov-b"));
        assert_eq!(rows[1].model.as_deref(), Some("model-b"));

        let wire = crate::provider::wire::sanitize_for_wire(&messages);
        let body = serde_json::to_string(&*wire).unwrap();
        for key in ["_reasoning", "_provider_id", "_model", "thinking it through"] {
            assert!(!body.contains(key), "{key} reached the wire: {body}");
        }
    }

    /// Regression for the bug where `save_messages` never wrote the
    /// generated `id` back onto the in-memory `Value`s it persisted: every
    /// repeat call in the same turn (this fires after nearly every step)
    /// saw the same already-saved messages as new again and re-inserted
    /// them under fresh UUIDs, growing the table ~quadratically per turn.
    #[tokio::test]
    async fn save_messages_is_idempotent_across_repeat_calls_with_the_same_vec() {
        let pool = test_pool().await;
        sessions::create_session(&pool, "sess-1", "Test")
            .await
            .unwrap();
        let builder = ContextBuilder::new(pool.clone(), TokenManagementConfig::default(), 2);

        let mut messages = vec![
            json!({"role": "user", "content": "hello"}),
            json!({"role": "assistant", "content": "hi there"}),
        ];

        builder
            .save_messages("sess-1", &mut messages)
            .await
            .unwrap();
        // Same call again with the SAME vec, as loop_.rs does after every
        // subsequent step in a turn — messages already saved must be
        // recognized as such via the `id` this call should have written back.
        builder
            .save_messages("sess-1", &mut messages)
            .await
            .unwrap();

        let rows = messages::get_messages_by_session(&pool, "sess-1")
            .await
            .unwrap();
        assert_eq!(
            rows.len(),
            2,
            "messages must not be duplicated across repeat save_messages calls"
        );

        // And every message in the vec should now carry the id that was
        // written back, not still be missing one.
        for msg in &messages {
            assert!(msg.get("id").and_then(|v| v.as_str()).is_some());
        }
    }

    /// #3 regression: ids are now claimed on the in-memory messages BEFORE
    /// the insert (so a later re-save can't re-generate fresh UUIDs for the
    /// same content and duplicate rows). On a failed save the claim tokens
    /// must be REVERTED — otherwise a message that never reached the DB
    /// would be silently skipped forever on the next save.
    #[tokio::test]
    async fn failed_save_reverts_claimed_ids_so_a_retry_can_persist() {
        let pool = test_pool().await;
        sessions::create_session(&pool, "sess-1", "Test")
            .await
            .unwrap();
        let builder = ContextBuilder::new(pool.clone(), TokenManagementConfig::default(), 2);

        let mut messages = vec![json!({"role": "user", "content": "hello"})];

        // Force a failure: saving against a session that doesn't exist trips
        // the FK constraint on insert (nothing is committed — the storage
        // save is atomic).
        let err = builder
            .save_messages("missing-session", &mut messages)
            .await;
        assert!(err.is_err(), "the failed save must return an error");

        // The claim token must have been reverted, not left behind.
        assert!(
            messages[0].get("id").is_none(),
            "a failed save must revert the claimed id"
        );

        // A retry against the real session succeeds and produces exactly ONE
        // row — no duplicates, no dropped tail.
        builder
            .save_messages("sess-1", &mut messages)
            .await
            .unwrap();
        let rows = messages::get_messages_by_session(&pool, "sess-1")
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].content.as_deref(), Some("hello"));
    }

    /// Prompt-determinism regression: two `build_messages` calls with
    /// identical inputs must produce byte-identical output, or llama-server's
    /// KV prefix cache misses on every turn instead of hitting the shared
    /// prefix. Covers head layers 1-5 plus live-tail ordering.
    #[tokio::test]
    async fn build_messages_is_byte_identical_across_repeat_calls_with_identical_input() {
        let pool = test_pool().await;
        sessions::create_session(&pool, "sess-1", "Test")
            .await
            .unwrap();
        let builder = ContextBuilder::new(pool.clone(), TokenManagementConfig::default(), 2);

        let mut seed = vec![json!({"role": "user", "content": "hello"})];
        builder.save_messages("sess-1", &mut seed).await.unwrap();

        let first = builder
            .build_messages(
                "sess-1",
                "next message",
                None,
                None,
                None,
                Some("C:\\chat"),
                Some("C:\\cwd"),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        let second = builder
            .build_messages(
                "sess-1",
                "next message",
                None,
                None,
                None,
                Some("C:\\chat"),
                Some("C:\\cwd"),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();

        assert_eq!(
            serde_json::to_string(&first).unwrap(),
            serde_json::to_string(&second).unwrap(),
            "build_messages must be byte-identical across calls with identical input"
        );
    }

    /// Companion to the byte-identity test above, for `thought_seed`: `None`
    /// must be byte-identical to the no-seed baseline (zero prompt delta,
    /// same contract as `ap_hints`/`retrieved`), and `Some` must change only
    /// the trailing region — every message up to and including the new user
    /// message stays byte-identical, with exactly one trailing `assistant`
    /// message appended after it.
    #[tokio::test]
    async fn build_messages_thought_seed_only_changes_the_trailing_region() {
        let pool = test_pool().await;
        sessions::create_session(&pool, "sess-1", "Test")
            .await
            .unwrap();
        let builder = ContextBuilder::new(pool.clone(), TokenManagementConfig::default(), 2);
        let mut seed = vec![json!({"role": "user", "content": "hello"})];
        builder.save_messages("sess-1", &mut seed).await.unwrap();

        let baseline = builder
            .build_messages(
                "sess-1",
                "next",
                None,
                None,
                None,
                Some("C:\\c"),
                Some("C:\\w"),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        let with_empty_seed = builder
            .build_messages(
                "sess-1",
                "next",
                None,
                None,
                None,
                Some("C:\\c"),
                Some("C:\\w"),
                None,
                None,
                None,
                Some("   "),
            )
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_string(&baseline).unwrap(),
            serde_json::to_string(&with_empty_seed).unwrap(),
            "empty/None thought_seed must not change the prompt"
        );

        let with_seed = builder
            .build_messages(
                "sess-1",
                "next",
                None,
                None,
                None,
                Some("C:\\c"),
                Some("C:\\w"),
                None,
                None,
                None,
                Some("The user prefers terse answers."),
            )
            .await
            .unwrap();

        assert_eq!(
            with_seed.len(),
            baseline.len() + 1,
            "seeding must add exactly one trailing message"
        );
        // Every message up to and including the user message is untouched.
        assert_eq!(
            serde_json::to_string(&with_seed[..baseline.len()]).unwrap(),
            serde_json::to_string(&baseline).unwrap(),
            "thought_seed must never alter anything before the trailing seed message"
        );
        let last = with_seed.last().unwrap();
        assert_eq!(last.get("role").and_then(|r| r.as_str()), Some("assistant"));
        assert!(last
            .get("content")
            .and_then(|c| c.as_str())
            .map(|c| c.contains("The user prefers terse answers.") && c.starts_with("<think>"))
            .unwrap_or(false));
        // The user message must still be the second-to-last, unchanged.
        let user_msg = &with_seed[with_seed.len() - 2];
        assert_eq!(user_msg.get("role").and_then(|r| r.as_str()), Some("user"));
    }

    /// Guard against reviving the removed "Layer 3" tool-hints system
    /// message. Tools are sent to the provider via the real `tools` array
    /// (`agent::loop_::tools_to_openai_format`), which the chat template
    /// already renders — restating each tool's name/description a second
    /// time as system-prompt prose is what a Qwen3.6/llama-server session
    /// was observed reciting back verbatim instead of answering the user.
    #[tokio::test]
    async fn build_messages_never_restates_tool_descriptions_in_a_system_message() {
        let pool = test_pool().await;
        sessions::create_session(&pool, "sess-1", "Test")
            .await
            .unwrap();
        let builder = ContextBuilder::new(pool.clone(), TokenManagementConfig::default(), 2);

        let messages = builder
            .build_messages(
                "sess-1", "hello", None, None, None, None, None, None, None, None, None,
            )
            .await
            .unwrap();

        for m in &messages {
            if m.get("role").and_then(|r| r.as_str()) != Some("system") {
                continue;
            }
            let content = m.get("content").and_then(|c| c.as_str()).unwrap_or("");
            assert!(
                !content.contains("MCP tools") && !content.contains("Use these tools"),
                "system message resurrected the removed tool-hints layer: {content:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_stored_memory_block_keeps_the_previous_prompt_a_prefix() {
        // Turn 1's whole prompt (memory block included) must be a byte-exact
        // prefix of turn 2's, so the provider's prefix cache covers all of
        // it; and a block that repeats the last one is not injected again.
        let pool = test_pool().await;
        sessions::create_session(&pool, "sess-m", "Test").await.unwrap();
        let builder = ContextBuilder::new(pool.clone(), TokenManagementConfig::default(), 2);
        let mut seed = vec![json!({"role": "user", "content": "hello"})];
        builder.save_messages("sess-m", &mut seed).await.unwrap();
        let build = |msg: &'static str, hints: Option<&'static str>| {
            let b = &builder;
            async move {
                b.build_messages("sess-m", msg, None, None, None, None, None, None, hints, None, None)
                    .await
                    .unwrap()
            }
        };
        let wire = |m: &[Value]| crate::provider::wire::sanitize_for_wire(m).into_owned();

        let mut turn1 = build("q1", Some("[memory] A")).await;
        let sent1 = wire(&turn1);
        builder.save_messages("sess-m", &mut turn1).await.unwrap();
        let mut reply = vec![json!({"role": "assistant", "content": "r1"})];
        builder.save_messages("sess-m", &mut reply).await.unwrap();

        let mut turn2 = build("q2", Some("[memory] B")).await;
        let sent2 = wire(&turn2);
        assert_eq!(
            serde_json::to_string(&sent2[..sent1.len()]).unwrap(),
            serde_json::to_string(&sent1).unwrap(),
            "turn 1's prompt must be a byte-exact prefix of turn 2's"
        );
        assert!(sent2.iter().any(|m| m["content"] == "[memory] B"), "the new block is injected");
        builder.save_messages("sess-m", &mut turn2).await.unwrap();
        let mut reply = vec![json!({"role": "assistant", "content": "r2"})];
        builder.save_messages("sess-m", &mut reply).await.unwrap();

        // Same block again: nothing new before q3.
        let turn3 = wire(&build("q3", Some("[memory] B")).await);
        let blocks = turn3.iter().filter(|m| m["content"] == "[memory] B").count();
        assert_eq!(blocks, 1, "an unchanged block is carried by the stored copy only");
        assert_eq!(turn3[turn3.len() - 2]["content"], "r2", "no block right before the new message");
    }

    /// A stored reply carries its reasoning only for the model that wrote it,
    /// and the prompt of the next turn still starts with this turn's.
    #[tokio::test]
    async fn stored_reasoning_goes_back_to_its_own_model_and_keeps_the_prefix() {
        let pool = test_pool().await;
        sessions::create_session(&pool, "sess-r", "Test")
            .await
            .unwrap();
        let builder = ContextBuilder::new(pool.clone(), TokenManagementConfig::default(), 2);
        let build = |target: Option<(&'static str, &'static str)>, msg: &'static str| {
            let b = &builder;
            async move {
                b.build_messages_for(
                    target, "sess-r", msg, None, None, None, None, None, None, None, None, None,
                )
                .await
                .unwrap()
            }
        };
        let wire = |m: &[Value]| crate::provider::wire::prepare_for_wire(m, "p", "m").into_owned();
        let mut turn = build(Some(("p", "m")), "q1").await;
        turn.push(json!({
            "role": "assistant", "content": "a1", "_reasoning": "plan",
            "_provider_id": "p", "_model": "m",
            "_reasoning_blocks": [{"type": "thinking", "thinking": "plan plan plan", "signature": "s"}],
        }));
        let sent = wire(&turn);
        builder.save_messages("sess-r", &mut turn).await.unwrap();

        let next = build(Some(("p", "m")), "q2").await;
        assert_eq!(
            serde_json::to_string(&wire(&next)[..sent.len()]).unwrap(),
            serde_json::to_string(&sent).unwrap(),
        );
        assert!(sent.last().unwrap()["reasoning_blocks"].is_array());
        // Counts agree with a recount (debug builds assert it).
        assert!(count_messages_tokens(&next) > 0);

        let other = build(Some(("p", "other")), "q2").await;
        assert!(other.iter().all(|m| m.get(reasoning_echo::KEY).is_none()));
    }

    /// Adaptive-Pathway hints are injected into the tail region (immediately
    /// before the new user message) so the stable head stays byte-identical
    /// for prefix caching. Asserting: (1) `None` and an empty/whitespace
    /// block both produce hints-free output (zero prompt delta), and (2) a
    /// non-empty block appears as a system message adjacent to the final
    /// (user) message, not mixed into the head layers.
    #[tokio::test]
    async fn build_messages_injects_ap_hints_in_tail_not_head() {
        let pool = test_pool().await;
        sessions::create_session(&pool, "sess-1", "Test")
            .await
            .unwrap();
        let builder = ContextBuilder::new(pool.clone(), TokenManagementConfig::default(), 2);
        let mut seed = vec![json!({"role": "user", "content": "hello"})];
        builder.save_messages("sess-1", &mut seed).await.unwrap();

        let none = builder
            .build_messages(
                "sess-1",
                "next",
                None,
                None,
                None,
                Some("C:\\c"),
                Some("C:\\w"),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        let empty = builder
            .build_messages(
                "sess-1",
                "next",
                None,
                None,
                None,
                Some("C:\\c"),
                Some("C:\\w"),
                None,
                Some("   "),
                None,
                None,
            )
            .await
            .unwrap();
        // Zero prompt delta when there's no usable hint block.
        assert_eq!(
            serde_json::to_string(&none).unwrap(),
            serde_json::to_string(&empty).unwrap(),
            "empty/None AP hints must not change the prompt"
        );

        let with_hints = builder
            .build_messages(
                "sess-1",
                "next",
                None,
                None,
                None,
                Some("C:\\c"),
                Some("C:\\w"),
                None,
                Some("Use write instead of edit for new files."),
                None,
                None,
            )
            .await
            .unwrap();

        let system_count = with_hints
            .iter()
            .filter(|m| m.get("role").and_then(|r| r.as_str()) == Some("system"))
            .count();
        let hints_system = with_hints
            .iter()
            .filter(|m| {
                m.get("role").and_then(|r| r.as_str()) == Some("system")
                    && m.get("content")
                        .and_then(|c| c.as_str())
                        .map(|c| c.contains("Use write instead of edit for new files."))
                        .unwrap_or(false)
            })
            .count();
        assert_eq!(hints_system, 1, "exactly one AP hint system message");
        // Injected verbatim. The engine's `antisycophancy::render_block`
        // already emits its own section headers and footer; this used to add
        // a second `[Adaptive Pathway hints]` wrapper on top, naming a
        // retired subsystem and giving the block two nested labels.
        assert!(
            !with_hints.iter().any(|m| m
                .get("content")
                .and_then(|c| c.as_str())
                .map(|c| c.contains("Adaptive Pathway hints"))
                .unwrap_or(false)),
            "the recall block must be injected verbatim, not re-wrapped"
        );
        // The hint message must sit immediately before the last (user) message.
        let last = with_hints.last().unwrap();
        assert_eq!(
            last.get("role").and_then(|r| r.as_str()),
            Some("user"),
            "new user message must stay last"
        );
        let second_last = &with_hints[with_hints.len() - 2];
        assert!(
            second_last
                .get("content")
                .and_then(|c| c.as_str())
                .map(|c| c.contains("Use write instead of edit for new files."))
                .unwrap_or(false),
            "hints must be in the tail (second-to-last), not the head"
        );
        // With hints, the head (non-hint system messages + live tail) must equal
        // the hints-free build minus exactly the injected block — assert the
        // count differs by only the one hint message.
        assert_eq!(
            with_hints.len(),
            none.len() + 1,
            "hint injection must add exactly one message"
        );
        let _ = system_count;
    }

    #[test]
    fn test_row_to_message_basic() {
        let row = crate::storage::messages::MessageRow {
            rowid: 1,
            id: "msg-1".into(),
            session_id: "sess-1".into(),
            role: "user".into(),
            content: Some("Hello".into()),
            tool_calls: None,
            tool_call_id: None,
            token_count: Some(5),
            content_format: Some("text".into()),
            created_at: None,
            reasoning: None,
            provider_id: None,
            model: None,
            memory_block: None,
            memory_trace: None,
            reasoning_blocks: None,
            tool_failed: None,
            no_learn: false,
        };
        let msg = row_to_message(&row);
        assert_eq!(msg.get("role").and_then(|r| r.as_str()), Some("user"));
        assert_eq!(msg.get("content").and_then(|c| c.as_str()), Some("Hello"));
    }

    /// Regression: when the first user message has images, its stored
    /// `content` is a blocks JSON array full of base64 payloads — and that
    /// raw JSON used to be inlined into the `[Original request]` anchor,
    /// i.e. into the permanent system head of every turn. Non-text blocks
    /// must collapse to a `[N image(s) attached]` placeholder.
    #[tokio::test]
    async fn build_messages_anchor_collapses_image_blocks_to_a_placeholder() {
        let pool = test_pool().await;
        sessions::create_session(&pool, "sess-1", "Test")
            .await
            .unwrap();
        let builder = ContextBuilder::new(pool.clone(), TokenManagementConfig::default(), 2);

        let base64_payload = "QUJD".repeat(1000); // ~4KB of stand-in base64
        let mut seed = vec![json!({
            "role": "user",
            "content": [
                {"type": "text", "text": "what is in this picture?"},
                {"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{base64_payload}")}},
            ]
        })];
        builder.save_messages("sess-1", &mut seed).await.unwrap();

        // Not folded yet: sent again as it was, images included.
        let messages = builder
            .build_messages(
                "sess-1", "next", None, None, None, None, None, None, None, None, None,
            )
            .await
            .unwrap();
        let first = messages.iter().find(|m| m["role"] == "user").unwrap();
        assert!(
            first["content"].is_array(),
            "the first turn's message, unchanged"
        );
        assert!(!messages.iter().any(|m| m["content"]
            .as_str()
            .is_some_and(|c| c.contains("[Original request]"))));

        // Folded by compaction: anchored in the head, without the payload.
        sqlx::query(
            "UPDATE sessions SET compacted_through_rowid = \
             (SELECT MAX(rowid) FROM messages) WHERE id = 'sess-1'",
        )
        .execute(&pool)
        .await
        .unwrap();
        let messages = builder
            .build_messages(
                "sess-1", "next", None, None, None, None, None, None, None, None, None,
            )
            .await
            .unwrap();

        let anchor = messages
            .iter()
            .find(|m| {
                m.get("content")
                    .and_then(|c| c.as_str())
                    .map(|c| c.contains("[Original request]"))
                    .unwrap_or(false)
            })
            .expect("the anchor system message must exist");
        let anchor_text = anchor["content"].as_str().unwrap();
        assert!(
            anchor_text.contains("what is in this picture?"),
            "the text block survives: {anchor_text:?}"
        );
        assert!(
            anchor_text.contains("[1 image(s) attached]"),
            "the image collapses to a placeholder: {anchor_text:?}"
        );
        assert!(
            !anchor_text.contains(&base64_payload[..64]),
            "no base64 in the permanent system head"
        );
    }

    /// The anchor holds the request, not the prompt an app wrapped it in, when
    /// the session names the tag; the live message is still sent whole.
    #[tokio::test]
    async fn the_anchor_keeps_only_the_users_words_when_the_session_names_the_tag() {
        let pool = test_pool().await;
        sessions::create_session(&pool, "sess-1", "Test")
            .await
            .unwrap();
        let builder = ContextBuilder::new(pool.clone(), TokenManagementConfig::default(), 2);
        let prompt = "Rules.\n<note>A long note.</note>\n<user_message>\nFix the title.\n</user_message>";
        let mut seed = vec![json!({"role": "user", "content": prompt})];
        builder.save_messages("sess-1", &mut seed).await.unwrap();
        let build = || {
            builder.build_messages(
                "sess-1", "next", None, None, None, None, None, None, None, None, None,
            )
        };
        let anchor = |messages: &[Value]| {
            messages
                .iter()
                .filter_map(|m| m["content"].as_str())
                .find(|c| c.starts_with("[Original request]"))
                .map(str::to_string)
        };
        sessions::update_metadata_with(&pool, "sess-1", |_| {
            json!({"user_text_tag": "user_message"})
        })
        .await
        .unwrap();
        let live = build().await.unwrap();
        assert!(live.iter().any(|m| m["content"] == prompt), "sent whole");
        assert_eq!(anchor(&live), None);

        sqlx::query(
            "UPDATE sessions SET compacted_through_rowid = \
             (SELECT MAX(rowid) FROM messages) WHERE id = 'sess-1'",
        )
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(
            anchor(&build().await.unwrap()).as_deref(),
            Some("[Original request]\nFix the title.")
        );
        sessions::update_metadata_with(&pool, "sess-1", |_| json!({}))
            .await
            .unwrap();
        assert_eq!(
            anchor(&build().await.unwrap()),
            Some(format!("[Original request]\n{prompt}"))
        );
    }

    /// Regression: the thought-seed prefill (a trailing `<think>` assistant
    /// message with no id) used to be persisted into the transcript by
    /// `save_messages`. `strip_trailing_thought_seed` must remove exactly
    /// that message — and only that message — before persistence.
    #[tokio::test]
    async fn thought_seed_is_stripped_before_persistence() {
        let pool = test_pool().await;
        sessions::create_session(&pool, "sess-1", "Test")
            .await
            .unwrap();
        let builder = ContextBuilder::new(pool.clone(), TokenManagementConfig::default(), 2);
        let mut seed = vec![json!({"role": "user", "content": "hello"})];
        builder.save_messages("sess-1", &mut seed).await.unwrap();

        let mut messages = builder
            .build_messages(
                "sess-1",
                "next",
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some("The user prefers terse answers."),
            )
            .await
            .unwrap();

        let stripped =
            strip_trailing_thought_seed(&mut messages).expect("the seed message must be stripped");
        assert_eq!(stripped["role"], "assistant");
        assert!(stripped["content"]
            .as_str()
            .unwrap()
            .contains("The user prefers terse answers."));
        // The user message is now last again.
        assert_eq!(
            messages
                .last()
                .unwrap()
                .get("role")
                .and_then(|r| r.as_str()),
            Some("user")
        );

        // Persisting the stripped vec must not write any `<think>` content.
        builder
            .save_messages("sess-1", &mut messages)
            .await
            .unwrap();
        let rows = messages::get_messages_by_session(&pool, "sess-1")
            .await
            .unwrap();
        assert!(
            rows.iter().all(|r| {
                r.content
                    .as_deref()
                    .map(|c| !c.contains("<think>"))
                    .unwrap_or(true)
            }),
            "no persisted row may contain the thought seed: {rows:?}"
        );
    }

    /// A trailing assistant message that is NOT a thought seed (a real,
    /// already-persisted reply — it has an `id`) must never be stripped.
    #[test]
    fn strip_trailing_thought_seed_leaves_real_assistant_messages() {
        let mut messages = vec![
            json!({"role": "user", "content": "hi"}),
            json!({"id": "m-1", "role": "assistant", "content": "<think>\nreal reply"}),
        ];
        assert!(strip_trailing_thought_seed(&mut messages).is_none());
        assert_eq!(messages.len(), 2);
    }

    /// Regression: Kitty's `{data, mime_type}` image wire shape (no `type` key)
    /// must become an OpenAI `image_url` content part, or a strict endpoint
    /// (DashScope/Qwen) 400s on the first turn with "item must be dict and
    /// key[type] should in dict".
    #[test]
    fn image_blocks_are_normalized_to_openai_image_url_parts() {
        let out = normalize_image_block(&json!({"data": "QUJD", "mime_type": "image/jpeg"}));
        assert_eq!(out["type"], "image_url");
        assert_eq!(out["image_url"]["url"], "data:image/jpeg;base64,QUJD");

        // Missing mime falls back to png rather than producing a typeless block.
        let out = normalize_image_block(&json!({"data": "QUJD"}));
        assert_eq!(out["image_url"]["url"], "data:image/png;base64,QUJD");

        // An already-normalized block (has `type`) is passed through untouched.
        let already =
            json!({"type": "image_url", "image_url": {"url": "data:image/png;base64,ZZ"}});
        assert_eq!(normalize_image_block(&already), already);
    }

    #[test]
    fn back_to_back_plain_assistant_messages_are_joined() {
        let msgs = vec![
            json!({"role": "user", "content": "go"}),
            json!({"role": "assistant", "content": "Started."}),
            json!({"role": "assistant", "content": "Wave 1 done.", "_token_hint": 3}),
            json!({"role": "assistant", "content": "Report."}),
            json!({"role": "assistant", "content": null, "tool_calls": [{"id": "c"}]}),
            json!({"role": "assistant", "content": "After a tool call."}),
        ];
        let out = merge_adjacent_assistant_text(msgs);
        assert_eq!(out.len(), 4);
        assert_eq!(out[1]["content"], "Started.\n\nWave 1 done.\n\nReport.");
        assert!(out[2].get("tool_calls").is_some());
        assert_eq!(out[3]["content"], "After a tool call.");
    }

    #[tokio::test]
    async fn turn_one_memory_block_survives_onto_turn_two_and_dedups() {
        let pool = test_pool().await;
        sessions::create_session(&pool, "sess-t1", "Test").await.unwrap();
        let builder = ContextBuilder::new(pool.clone(), TokenManagementConfig::default(), 2);
        let wire = |m: &[Value]| crate::provider::wire::sanitize_for_wire(m).into_owned();

        // Turn 0 (very first turn in session) receives `[memory] T0`.
        let mut turn0 = builder
            .build_messages(
                "sess-t1",
                "first question",
                None,
                None,
                None,
                None,
                None,
                None,
                Some("[memory] T0"),
                None,
                None,
            )
            .await
            .unwrap();
        let sent0 = wire(&turn0);
        builder.save_messages("sess-t1", &mut turn0).await.unwrap();
        let mut reply0 = vec![json!({"role": "assistant", "content": "answer 0"})];
        builder.save_messages("sess-t1", &mut reply0).await.unwrap();

        // Turn 1 repeats `[memory] T0`: Turn 0's block stays before the first
        // message, so it must appear once (not duplicated before `second question`).
        let turn1 = wire(
            &builder
                .build_messages(
                    "sess-t1",
                    "second question",
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    Some("[memory] T0"),
                    None,
                    None,
                )
                .await
                .unwrap(),
        );
        let count = turn1.iter().filter(|m| m["content"] == "[memory] T0").count();
        assert_eq!(
            serde_json::to_string(&turn1[..sent0.len()]).unwrap(),
            serde_json::to_string(&sent0).unwrap(),
            "the very first prompt must be a byte-exact prefix of the second turn's"
        );
        assert_eq!(count, 1, "Turn 0 memory block stays anchored once without re-injection");
        assert_eq!(turn1[turn1.len() - 2]["content"], "answer 0");
    }

    #[tokio::test]
    async fn independent_memory_section_delta_omits_unchanged_pathway_and_keeps_prefix_determinism() {
        let pool = test_pool().await;
        sessions::create_session(&pool, "sess-split", "Test").await.unwrap();
        let builder = ContextBuilder::new(pool.clone(), TokenManagementConfig::default(), 2);
        let mut seed = vec![json!({"role": "user", "content": "hello"})];
        builder.save_messages("sess-split", &mut seed).await.unwrap();
        let wire = |m: &[Value]| crate::provider::wire::sanitize_for_wire(m).into_owned();

        let pw = "[Working assumptions about you]\n- Reads ArXiv preprints";
        let mem1 = "## Relevant memory\nMost relevant: Fact 1\n\nIndex:\n- [p1] Fact 1";
        let mem2 = "## Relevant memory\nMost relevant: Fact 2\n\nIndex:\n- [p2] Fact 2";

        let combined1 = format!("{pw}\n\n{mem1}");
        let mut turn1 = builder
            .build_messages(
                "sess-split",
                "q1",
                None,
                None,
                None,
                None,
                None,
                None,
                Some(&combined1),
                None,
                None,
            )
            .await
            .unwrap();
        builder.save_messages("sess-split", &mut turn1).await.unwrap();
        let mut r1 = vec![json!({"role": "assistant", "content": "r1"})];
        builder.save_messages("sess-split", &mut r1).await.unwrap();

        // Turn 2: Pathway unchanged, Memorabilia updated -> only Memorabilia is injected.
        let combined2 = format!("{pw}\n\n{mem2}");
        let mut turn2 = builder
            .build_messages(
                "sess-split",
                "q2",
                None,
                None,
                None,
                None,
                None,
                None,
                Some(&combined2),
                None,
                None,
            )
            .await
            .unwrap();
        let sent2 = wire(&turn2);
        let tail_sys = sent2[sent2.len() - 2]["content"].as_str().unwrap();
        assert_eq!(tail_sys, mem2, "unchanged Pathway must not be re-injected when only Memorabilia changed");
        builder.save_messages("sess-split", &mut turn2).await.unwrap();
        let mut r2 = vec![json!({"role": "assistant", "content": "r2"})];
        builder.save_messages("sess-split", &mut r2).await.unwrap();

        // Turn 3 with same `{pw}\n\n{mem2}`: Turn 2 must remain a byte-exact prefix of Turn 3.
        let turn3 = builder
            .build_messages(
                "sess-split",
                "q3",
                None,
                None,
                None,
                None,
                None,
                None,
                Some(&combined2),
                None,
                None,
            )
            .await
            .unwrap();
        let sent3 = wire(&turn3);
        assert_eq!(
            serde_json::to_string(&sent3[..sent2.len()]).unwrap(),
            serde_json::to_string(&sent2).unwrap(),
            "turn 2 must be a byte-exact prefix of turn 3"
        );
        assert_eq!(sent3[sent3.len() - 2]["content"], "r2", "nothing new injected before q3");
    }
}
