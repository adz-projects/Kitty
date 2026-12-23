//! Structured-output summarizer chain (docs/ANDROID.md §4.3, D12).
//!
//! Successor to the old `agent::summarizer::SummarizerClient`, which spoke
//! Ollama's *native* `/api/chat` protocol directly — a hardcoded dependency
//! on Ollama that had no place surviving Phase 2b's retirement of managed
//! Ollama, even as a "fallback." Deleted rather than kept dark: a class whose
//! only job is talking to a process this app no longer runs is exactly the
//! kind of latent tie that phase was for.
//!
//! §4.3's chain, as actually implemented:
//!
//! 1. **Local summarizer** (`litert::LiteRtSummarizer`, Windows-only, feature
//!    `litert-engine`) — in-process LiteRT-LM generative model, grammar-free
//!    JSON extraction. Tried first when configured and enabled. (Android has no
//!    local summarizer at all — it goes straight to leg 2.)
//! 2. **`fallback = "session_model"`** (the default) — routes through the
//!    *same* [`ProviderRouter`] every chat turn uses, so whatever the user has
//!    configured (local, self-hosted, or a cloud key) serves the fallback too.
//!    No provider-specific code here: a plain "respond with JSON matching
//!    this schema" instruction appended to the messages, then
//!    [`crate::agent::json_extract::extract_json`] pulled out of the reply
//!    the same way the local path does.
//! 3. **`fallback = "off"`**, or every leg failed — an explicit `Err`.
//!    `agent::compaction::run_compaction` treats that as "skip this round,"
//!    never a failed turn.
//!
//! Call shapes, because the callers see different context and choices:
//! - [`SummarizerChain::structured_chat_summarize`] — chat compaction and
//!   titles, on the app's [`SummarizerModel`]. Has a session, so the fallback
//!   leg uses that session's own pinned provider.
//! - [`SummarizerChain::structured_chat_learning`] — adaptive-pathway's learn
//!   passes (turn-end through [`SessionSummarizer`], the idle sweep through
//!   [`SessionSummarizerFactory`]), on the app's [`LearningModel`].
//! - [`SummarizerChain::structured_chat_for_app`] — memorabilia extraction,
//!   which has an app but no session. The fallback leg uses that app's own
//!   default provider.
//! - [`SummarizerChain::structured_chat`] (the plain [`StructuredChat`] impl)
//!   — no session and no app. The fallback leg uses the router's current
//!   default provider ([`ProviderRouter::resolve_provider`] with no
//!   preference), which on a shared engine may be another app's: no memory
//!   pass uses it any more.

use std::sync::Arc;

use serde_json::{json, Value};

use crate::agent::learning_model::LearningModel;
use crate::agent::summarizer_model::SummarizerModel;

use adaptive_pathway::traits::StructuredChat;

use crate::config::SummarizerConfig;
use crate::provider::base::SamplingParams;
use crate::provider::router::ProviderRouter;
use crate::provider::sampling;

use super::json_extract::{extract_json, extract_truncated_json};

/// Hard ceiling on the total text `collect_text` accumulates for one
/// summarization (see #13). A legitimate summarization is a few KB at most —
/// the fallback call requests at most 1024 output tokens. A runaway provider
/// (or an unconstrained repetition loop) used to grow this unboundedly,
/// pinning the compaction/learn task with ever-growing memory. Past the
/// ceiling, `collect_text` stops draining and fails — the caller treats that
/// as "skip this round," never as a failed turn.
const MAX_SUMMARIZER_TEXT_CHARS: usize = 200_000;

/// Overall cap for one `via_router` fallback call, from request to full
/// stream drain (see #13). The per-chunk SSE idle timeout bounds silent
/// gaps and the providers' total-stream-duration cap (#10) bounds
/// dribble-alive streams — but both can legally hold an hour of wall time,
/// and a compaction/learn task must not be pinned for that long. A
/// summarization that hasn't finished in five minutes isn't going to.
pub(crate) const SUMMARIZER_OVERALL_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(300);

/// Output cap for one fallback summarizer call. Compaction reserves the same
/// amount of the window for the reply (`compaction::SUMMARIZER_REPLY_RESERVE`).
pub(crate) const SUMMARIZER_MAX_TOKENS: i32 = 4096;

/// The error of a local call that stopped because the user came back. Both
/// memory engines take an error saying "yielded" as "not now", not as a
/// failure of the text they were working on (`traits::is_yield`).
const YIELDED_TO_USER: &str = "the local model yielded to the user, who is back";

/// How often a yielding call looks for the user.
const RETURN_POLL: std::time::Duration = std::time::Duration::from_secs(1);

/// Time since the last keyboard or mouse input, `None` when it is not known.
type IdleClock = Arc<dyn Fn() -> Option<std::time::Duration> + Send + Sync>;

pub struct SummarizerChain {
    /// In-process local summarizer, when one is configured — the LiteRT-LM
    /// engine (`litert::LiteRtSummarizer`, Windows only). Implements
    /// [`StructuredChat`], so the chain is engine-agnostic. `None` = go straight
    /// to the router fallback (always the case on Android).
    local: Option<Arc<dyn StructuredChat + Send + Sync>>,
    router: Arc<ProviderRouter>,
    cfg: SummarizerConfig,
    /// The local summarizer's context window, when there is one.
    local_window: Option<i32>,
    /// Whether the user is at the machine. Unknown unless the host set it.
    idle: IdleClock,
}

/// Heuristic: did a provider reject our structured-output directive (HTTP 400,
/// unsupported `response_format` / `output_config` / `json_schema` / `format`)
/// rather than hitting a transient network, auth, or rate-limit failure?
fn is_schema_rejection_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    if lower.contains("401")
        || lower.contains("403")
        || lower.contains("429")
        || lower.contains("timeout")
        || lower.contains("timed out")
    {
        return false;
    }
    lower.contains("response_format")
        || lower.contains("json_schema")
        || lower.contains("output_config")
        || lower.contains("structured")
        || lower.contains("grammar")
        || lower.contains("schema")
}

impl SummarizerChain {
    pub fn new(
        local: Option<Arc<dyn StructuredChat + Send + Sync>>,
        router: Arc<ProviderRouter>,
        cfg: SummarizerConfig,
    ) -> Self {
        Self {
            local,
            router,
            cfg,
            local_window: None,
            idle: Arc::new(|| None),
        }
    }

    /// Tell the chain how long the user has been away, so background work on
    /// the local model stops when they return.
    pub fn with_idle_clock(
        mut self,
        idle: impl Fn() -> Option<std::time::Duration> + Send + Sync + 'static,
    ) -> Self {
        self.idle = Arc::new(idle);
        self
    }

    /// `Some(true)` when there was input in the last
    /// [`USER_BACK`](crate::overnight::USER_BACK), `None` when unknown.
    pub fn user_present(&self) -> Option<bool> {
        (self.idle)().map(|i| i < crate::overnight::USER_BACK)
    }

    /// Record the local summarizer's context window, so a pass can size its
    /// prompts to it (see `local_window`).
    pub fn with_local_window(mut self, window: Option<i32>) -> Self {
        self.local_window = window.filter(|_| self.local.is_some());
        self
    }

    /// The local summarizer's context window, if one is configured: work
    /// sized to the chat model's (larger) window would never fit it, and every
    /// such call would go to the provider instead.
    pub fn local_window(&self) -> Option<i32> {
        self.local_window
    }

    /// Try the local engine, if one is configured. `None` means "not available
    /// or it failed" — either way the caller moves on to the next leg. An
    /// unavailable/unconfigured engine returns `Err` from `structured_chat`,
    /// which is handled here identically to a genuine failure.
    async fn try_local(&self, messages: &[Value], schema: &Value) -> Option<Value> {
        let local = self.local.as_ref()?;
        match local.structured_chat(messages.to_vec(), schema).await {
            Ok(v) => Some(v),
            Err(e) => {
                // `warn`, not `debug`: the chat provider is only a fallback for
                // the local model, so every time it is used the log should say
                // why the local leg did not answer.
                tracing::warn!("local summarizer unavailable/failed, falling back: {e}");
                None
            }
        }
    }

    /// [`Self::try_local`] for background work: a call begun while the user
    /// was away is dropped when they return, which stops the generation
    /// (`litert::summarizer`), and answers [`YIELDED_TO_USER`]. The local
    /// model shares the GPU with everything on screen, and one call can run
    /// for minutes. A call begun with the user present (*Process now*, no
    /// schedule) was asked for as things are, and runs through.
    async fn try_local_yielding(
        &self,
        messages: &[Value],
        schema: &Value,
    ) -> Result<Option<Value>, String> {
        if self.local.is_none() {
            return Ok(None);
        }
        if self.user_present() != Some(false) {
            return Ok(self.try_local(messages, schema).await);
        }
        let back = async {
            loop {
                tokio::time::sleep(RETURN_POLL).await;
                if self.user_present() == Some(true) {
                    return;
                }
            }
        };
        tokio::select! {
            v = self.try_local(messages, schema) => Ok(v),
            _ = back => Err(YIELDED_TO_USER.into()),
        }
    }

    /// [`Self::local_only`] for work done while the user is away: `Err` when
    /// it stopped because they came back.
    pub async fn local_only_yielding(
        &self,
        messages: &[Value],
        schema: &Value,
    ) -> Result<Option<Value>, String> {
        self.try_local_yielding(messages, schema).await
    }

    /// The local model alone: `None` when there is none or it failed. For
    /// work that must not be billed to a provider when the local model is
    /// busy or missing.
    pub async fn local_only(&self, messages: &[Value], schema: &Value) -> Option<Value> {
        self.try_local(messages, schema).await
    }

    /// `provider_id` alone, after the local model has already been tried
    /// (`exchange_notes::ensure_notes`); refused when the fallback is off.
    pub async fn provider_only(
        &self,
        provider_id: &str,
        model: Option<String>,
        messages: Vec<Value>,
        schema: &Value,
        preemptible: bool,
    ) -> Result<Value, String> {
        if self.cfg.fallback == "off" {
            return Err("the provider fallback is disabled".into());
        }
        self.via_router_opts(provider_id, model, messages, schema, preemptible)
            .await
    }

    /// Ask `provider_id` (optionally with a specific `model`) to answer in
    /// JSON, and pull the object out of whatever text comes back.
    ///
    /// No provider gets special-cased: this is the same "instruct, then
    /// parse" approach every non-constrained-decode caller needs, whether the
    /// provider is a hosted API or a self-hosted server pointed at by a
    /// remote `ollama`-dialect profile (see `provider/sampling.rs` — that
    /// profile still gets its dedicated floor here too, via `router.sampling`).
    async fn via_router(
        &self,
        provider_id: &str,
        model: Option<String>,
        messages: Vec<Value>,
        schema: &Value,
    ) -> Result<Value, String> {
        self.via_router_opts(provider_id, model, messages, schema, true).await
    }

    /// [`Self::via_router`]; `preemptible` = false for work that must not
    /// yield to a chat (a forced compaction, which is what lets an overflowed
    /// chat fit again).
    async fn via_router_opts(
        &self,
        provider_id: &str,
        model: Option<String>,
        messages: Vec<Value>,
        schema: &Value,
        preemptible: bool,
    ) -> Result<Value, String> {
        let mut prompted = messages;
        prompted.push(json!({
            "role": "user",
            "content": format!(
                "Respond with JSON only, matching this schema:\n{}",
                serde_json::to_string(schema).unwrap_or_else(|_| "{}".into())
            ),
        }));

        // Deterministic-ish, same rationale as the local path's near-greedy
        // default — this is structured extraction, not prose. The reply cap
        // must fit the memory-slot schema (verbatim artifacts, decisions,
        // identifiers, facts): at 1024 a full reply was cut off, never parsed,
        // and the same chunk failed the same way on every later pass. On a
        // reasoning model the cap also covers the thinking.
        let requested = SamplingParams {
            temperature: Some(self.cfg.temperature),
            max_tokens: Some(SUMMARIZER_MAX_TOKENS),
            ..Default::default()
        };
        let sampling = sampling::merge(&requested, &self.router.sampling(provider_id));

        // Wrap the whole request + stream drain in an overall timeout (see
        // #13, SUMMARIZER_OVERALL_TIMEOUT): the per-chunk SSE idle timeout
        // only bounds gaps between bytes, and the provider's
        // total-stream-duration cap is long — neither may pin the compaction
        // or learn task for the full window, so this is a hard wall-clock cap.
        // A slot of its own on a server with several, so background work does
        // not evict a chat's cached prompt.
        let id_slot = self.router.parallel_slots(provider_id).filter(|&n| n > 1).map(|n| {
            crate::provider::slots::assign_slot(
                provider_id,
                crate::provider::slots::BACKGROUND_SLOT_KEY,
                n as usize,
            )
        });
        if preemptible {
            self.router
                .wait_for_turns(provider_id, SUMMARIZER_OVERALL_TIMEOUT)
                .await;
        }
        let mut preempt = self.router.preempt_signal(provider_id);
        preempt.mark_unchanged();
        let schema_spec = crate::provider::schema::ResponseSpec::schema(schema.clone());
        let text_spec = crate::provider::schema::ResponseSpec::text();
        let request = tokio::time::timeout(SUMMARIZER_OVERALL_TIMEOUT, async {
            let mut last_err = String::new();
            for (idx, spec) in [schema_spec, text_spec].into_iter().enumerate() {
                let stream = match self
                    .router
                    .chat_completion(
                        provider_id,
                        &prompted,
                        None,
                        sampling.clone(),
                        model.clone(),
                        id_slot,
                        crate::provider::queue::DAEMON_LANE,
                        crate::provider::queue::Priority::Background,
                        &spec,
                    )
                    .await
                {
                    Ok(s) => s,
                    Err(e) => {
                        last_err = format!(
                            "summarizer fallback call to '{provider_id}' failed: {e}"
                        );
                        if idx == 0 && is_schema_rejection_error(&last_err) {
                            tracing::debug!(
                                provider_id,
                                "provider rejected structured schema ({e}); retrying with plain text JSON mode"
                            );
                            continue;
                        }
                        return Err(last_err);
                    }
                };
                match collect_text(stream).await {
                    Ok(t) => return Ok(t),
                    Err(e) => {
                        last_err = e;
                        if idx == 0 && is_schema_rejection_error(&last_err) {
                            tracing::debug!(
                                provider_id,
                                "provider rejected structured schema mid-stream ({last_err}); retrying with plain text JSON mode"
                            );
                            continue;
                        }
                        return Err(last_err);
                    }
                }
            }
            Err(last_err)
        });
        let outcome = if preemptible {
            tokio::select! {
                o = request => o,
                _ = preempt.changed() => {
                    return Err(format!(
                        "summarizer call to '{provider_id}' yielded its slot to a chat"
                    ));
                }
            }
        } else {
            request.await
        };

        let text = match outcome {
            Ok(Ok(t)) => t,
            Ok(Err(e)) => return Err(e),
            Err(_) => {
                return Err(format!(
                    "summarizer fallback call to '{provider_id}' exceeded the {}s overall limit",
                    SUMMARIZER_OVERALL_TIMEOUT.as_secs()
                ))
            }
        };
        // A reply cut off at the cap keeps its complete part.
        extract_json(&text)
            .or_else(|| {
                let v = extract_truncated_json(&text)?;
                tracing::warn!(
                    "summarizer reply from '{provider_id}' was cut off; kept its complete part"
                );
                Some(v)
            })
            .ok_or_else(|| format!("provider '{provider_id}' produced no parseable JSON"))
    }

    /// Chat compaction's entry point — the fallback leg uses `provider_id`
    /// (the session's own pinned provider), not the daemon's default.
    ///
    /// `provider_id` is optional because the local leg must run regardless of
    /// whether one resolved: a fresh daemon with no providers registered yet
    /// (or a session whose provider vanished) should still get a local
    /// summarization pass, and only fail once *both* legs have nothing to
    /// offer — not skip local because there's nothing to fall back to.
    pub async fn structured_chat_for_session(
        &self,
        provider_id: Option<&str>,
        model: Option<String>,
        messages: Vec<Value>,
        schema: &Value,
    ) -> Result<Value, String> {
        self.structured_chat_for_session_opts(provider_id, model, messages, schema, true)
            .await
    }

    /// [`Self::structured_chat_for_session`]; `preemptible` = false keeps the
    /// provider leg from yielding its slot to a chat (see `via_router_opts`).
    pub async fn structured_chat_for_session_opts(
        &self,
        provider_id: Option<&str>,
        model: Option<String>,
        messages: Vec<Value>,
        schema: &Value,
        preemptible: bool,
    ) -> Result<Value, String> {
        self.local_then_provider(provider_id, model, messages, schema, preemptible)
            .await
    }

    /// [`Self::local_then_provider`] for memory learning: the local call
    /// yields to a returning user, and a yielded call is not sent to the
    /// provider instead.
    async fn learn_local_then_provider(
        &self,
        provider_id: Option<&str>,
        model: Option<String>,
        messages: Vec<Value>,
        schema: &Value,
        preemptible: bool,
    ) -> Result<Value, String> {
        if let Some(v) = self.try_local_yielding(&messages, schema).await? {
            return Ok(v);
        }
        self.provider_leg(provider_id, model, messages, schema, preemptible)
            .await
    }

    /// [`Self::structured_chat_for_session_opts`]'s body: local first, then
    /// `provider_id`.
    async fn local_then_provider(
        &self,
        provider_id: Option<&str>,
        model: Option<String>,
        messages: Vec<Value>,
        schema: &Value,
        preemptible: bool,
    ) -> Result<Value, String> {
        if let Some(v) = self.try_local(&messages, schema).await {
            return Ok(v);
        }
        self.provider_leg(provider_id, model, messages, schema, preemptible)
            .await
    }

    /// The provider half of [`Self::local_then_provider`].
    async fn provider_leg(
        &self,
        provider_id: Option<&str>,
        model: Option<String>,
        messages: Vec<Value>,
        schema: &Value,
        preemptible: bool,
    ) -> Result<Value, String> {
        if self.cfg.fallback == "off" {
            return Err("local summarizer unavailable and fallback is disabled".into());
        }
        let provider_id = provider_id
            .ok_or_else(|| "no provider available for the summarizer fallback".to_string())?;
        self.via_router_opts(provider_id, model, messages, schema, preemptible).await
    }

    /// Chat compaction's and titles' entry point: runs on the app's chosen
    /// [`SummarizerModel`]. `provider_id`/`model` are the chat's own.
    ///
    /// - `Local`: the local model, then the chat's provider (as before).
    /// - `Chat`: the chat's provider, then the local model if that fails.
    /// - `Provider`: the chosen provider, then `Local`'s order.
    pub async fn structured_chat_summarize(
        &self,
        choice: &SummarizerModel,
        provider_id: Option<&str>,
        model: Option<String>,
        messages: Vec<Value>,
        schema: &Value,
        preemptible: bool,
    ) -> Result<Value, String> {
        match choice {
            SummarizerModel::Local => {
                self.local_then_provider(provider_id, model, messages, schema, preemptible)
                    .await
            }
            SummarizerModel::Chat => {
                if let Some(pid) = provider_id {
                    match self
                        .via_router_opts(pid, model.clone(), messages.clone(), schema, preemptible)
                        .await
                    {
                        Ok(v) => return Ok(v),
                        Err(e) => tracing::warn!(
                            "summarizing on the chat's provider failed ({e}); trying the local model"
                        ),
                    }
                }
                self.try_local(&messages, schema)
                    .await
                    .ok_or_else(|| "the chat's provider failed and no local model answered".into())
            }
            SummarizerModel::Provider { provider_id: chosen, model: chosen_model } => {
                match self
                    .via_router_opts(chosen, chosen_model.clone(), messages.clone(), schema, preemptible)
                    .await
                {
                    Ok(v) => Ok(v),
                    Err(e) => {
                        tracing::warn!(
                            "summarizing on the chosen model '{chosen}' failed ({e}); \
                             falling back to the local model / chat provider"
                        );
                        self.local_then_provider(provider_id, model, messages, schema, preemptible)
                            .await
                    }
                }
            }
        }
    }

    /// Memory learning's entry point: runs on the app's chosen
    /// [`LearningModel`]. `own_provider`/`own_model` are the chat's (or, for
    /// a pass with no chat, the app's) provider: what `auto` falls back to
    /// and what `chat` tries first. A chosen provider that fails falls back
    /// to `auto`, so a removed or broken choice never stops learning.
    pub async fn structured_chat_learning(
        &self,
        choice: &LearningModel,
        own_provider: Option<&str>,
        own_model: Option<String>,
        messages: Vec<Value>,
        schema: &Value,
        preemptible: bool,
    ) -> Result<Value, String> {
        match choice {
            LearningModel::Auto => {
                self.learn_local_then_provider(own_provider, own_model, messages, schema, preemptible)
                    .await
            }
            LearningModel::Chat => {
                if let Some(pid) = own_provider {
                    match self
                        .via_router_opts(pid, own_model.clone(), messages.clone(), schema, preemptible)
                        .await
                    {
                        Ok(v) => return Ok(v),
                        Err(e) => tracing::warn!(
                            "memory learning on the chat's provider failed ({e}); trying the helper model"
                        ),
                    }
                }
                self.try_local_yielding(&messages, schema)
                    .await?
                    .ok_or_else(|| "chat provider failed and the helper model is unavailable".into())
            }
            LearningModel::Provider { provider_id, model } => {
                match self
                    .via_router_opts(provider_id, model.clone(), messages.clone(), schema, preemptible)
                    .await
                {
                    Ok(v) => Ok(v),
                    Err(e) => {
                        tracing::warn!(
                            "memory learning on the chosen model '{provider_id}' failed ({e}); \
                             falling back to the helper model / chat provider"
                        );
                        self.learn_local_then_provider(own_provider, own_model, messages, schema, preemptible)
                            .await
                    }
                }
            }
        }
    }

    /// The provider a pass belonging to `app_id` but no one chat falls back
    /// to: its default card, else the healthiest provider *it* can see.
    pub fn app_provider(&self, app_id: &str, app_default: Option<&str>) -> Option<String> {
        self.router.resolve_provider_for_app(app_id, None, app_default).ok()
    }

    /// For a pass that belongs to an app but no one session (memorabilia
    /// extraction): local first, then that app's own provider — its default
    /// card, else the healthiest provider *it* can see. Never another app's.
    pub async fn structured_chat_for_app(
        &self,
        app_id: &str,
        app_default: Option<&str>,
        messages: Vec<Value>,
        schema: &Value,
    ) -> Result<Value, String> {
        if let Some(v) = self.try_local(&messages, schema).await {
            return Ok(v);
        }
        if self.cfg.fallback == "off" {
            return Err("local summarizer unavailable and fallback is disabled".into());
        }
        let provider_id = self
            .router
            .resolve_provider_for_app(app_id, None, app_default)
            .map_err(|e| format!("no summarizer fallback provider for {app_id}: {e}"))?;
        self.via_router(&provider_id, None, messages, schema).await
    }
}

/// Drain a chat-completion stream into its text. Any content is success —
/// providers that only ever signal failure via `error_type` (the 88bugs #62
/// dead field, still not read by the agent loop) still surface here as content.
/// The accumulated text is capped at [`MAX_SUMMARIZER_TEXT_CHARS`] (see #13):
/// a runaway provider can't grow the turn's memory without bound.
async fn collect_text(
    mut stream: std::pin::Pin<Box<dyn futures::Stream<Item = crate::provider::base::Delta> + Send>>,
) -> Result<String, String> {
    use futures::StreamExt;

    let mut text = String::new();
    let mut chars = 0usize;
    let mut error: Option<String> = None;
    while let Some(delta) = stream.next().await {
        if let Some(c) = delta.content {
            chars += c.chars().count();
            if chars > MAX_SUMMARIZER_TEXT_CHARS {
                return Err(format!(
                    "summarizer output exceeded the {}-char ceiling; provider not converging",
                    MAX_SUMMARIZER_TEXT_CHARS
                ));
            }
            text.push_str(&c);
        }
        if let Some(e) = delta.error_type {
            error = Some(e);
        }
    }
    if text.trim().is_empty() {
        return Err(error.unwrap_or_else(|| "provider returned no content".into()));
    }
    Ok(text)
}

/// The chain pinned to one session's provider and model: what a pass *about*
/// that session should use, so a chat's text is only ever sent to the
/// provider that chat is already on. The engine serves several apps, and the
/// sessionless fallback below picks whichever provider is healthiest across
/// all of them — another app's, possibly.
pub struct SessionSummarizer {
    pub chain: Arc<SummarizerChain>,
    pub provider_id: Option<String>,
    pub model: Option<String>,
    /// Where the app's [`LearningModel`] is read from (per call), with the
    /// app it belongs to. `None` means `auto`.
    pub learning: Option<(sqlx::SqlitePool, String)>,
}

#[async_trait::async_trait]
impl StructuredChat for SessionSummarizer {
    async fn structured_chat(&self, messages: Vec<Value>, schema: &Value) -> Result<Value, String> {
        let choice = match &self.learning {
            Some((pool, app_id)) => crate::agent::learning_model::get(pool, app_id).await,
            None => LearningModel::Auto,
        };
        self.chain
            .structured_chat_learning(
                &choice,
                self.provider_id.as_deref(),
                self.model.clone(),
                messages,
                schema,
                true,
            )
            .await
    }
}

/// Hands adaptive-pathway's idle sweep a [`SessionSummarizer`] for each
/// session it learns from, bound to the provider and model stored in that
/// session's metadata. The sweep used the sessionless chain, whose fallback is
/// the router's default — on a shared engine, possibly another app's provider.
#[derive(Clone)]
pub struct SessionSummarizerFactory {
    pub chain: Arc<SummarizerChain>,
    pub pool: sqlx::SqlitePool,
    pub app_id: Option<String>,
}

impl SessionSummarizerFactory {
    fn learning(&self) -> Option<(sqlx::SqlitePool, String)> {
        self.app_id.clone().map(|a| (self.pool.clone(), a))
    }
}

#[async_trait::async_trait]
impl adaptive_pathway::traits::SessionChat for SessionSummarizerFactory {
    type Chat = SessionSummarizer;

    async fn for_session(&self, session_id: &str) -> SessionSummarizer {
        let metadata: Option<Option<String>> =
            sqlx::query_scalar("SELECT metadata FROM sessions WHERE id = ?")
                .bind(session_id)
                .fetch_optional(&self.pool)
                .await
                .unwrap_or_else(|e| {
                    tracing::warn!("could not read session {session_id} for its provider: {e}");
                    None
                });
        let metadata: Value = metadata
            .flatten()
            .and_then(|m| serde_json::from_str(&m).ok())
            .unwrap_or(Value::Null);
        let field = |key: &str| {
            metadata
                .get(key)
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .map(String::from)
        };
        SessionSummarizer {
            chain: self.chain.clone(),
            provider_id: field("provider"),
            model: field("model"),
            learning: self.learning(),
        }
    }

    /// A pass about no one chat (cross-session synthesis): the app's own
    /// provider, never the router's cross-app default.
    async fn for_background(&self) -> SessionSummarizer {
        let provider_id = match &self.app_id {
            Some(app_id) => {
                let app_default = crate::storage::apps::get_app(&self.pool, app_id)
                    .await
                    .ok()
                    .flatten()
                    .and_then(|a| a.default_provider_id);
                self.chain.app_provider(app_id, app_default.as_deref())
            }
            None => None,
        };
        SessionSummarizer {
            chain: self.chain.clone(),
            provider_id,
            model: None,
            learning: self.learning(),
        }
    }
}

/// Sessionless entry point, for passes with no session to take a provider
/// from (adaptive-pathway's background consolidation) — uses the router's
/// current default.
#[async_trait::async_trait]
impl StructuredChat for SummarizerChain {
    async fn structured_chat(&self, messages: Vec<Value>, schema: &Value) -> Result<Value, String> {
        if let Some(v) = self.try_local(&messages, schema).await {
            return Ok(v);
        }
        if self.cfg.fallback == "off" {
            return Err("local summarizer unavailable and fallback is disabled".into());
        }
        let (provider_id, model) = self
            .router
            .resolve_provider(None)
            .await
            .map_err(|e| format!("no summarizer fallback provider available: {e}"))?;
        self.via_router(&provider_id, model, messages, schema).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ProviderConfig;

    fn cfg(fallback: &str) -> SummarizerConfig {
        SummarizerConfig {
            fallback: fallback.into(),
            ..Default::default()
        }
    }

    fn chain(router: Arc<ProviderRouter>, fallback: &str) -> SummarizerChain {
        SummarizerChain::new(None, router, cfg(fallback))
    }

    /// A pass about one session never borrows another provider: with no
    /// provider of its own it fails, instead of taking the router's
    /// healthiest — which on a shared engine may be another app's.
    #[tokio::test]
    async fn a_session_summarizer_never_falls_back_to_another_provider() {
        let router = Arc::new(ProviderRouter::default());
        router.register_openai("someone-elses", ProviderConfig::default());
        let session = SessionSummarizer {
            chain: Arc::new(chain(router, "session_model")),
            provider_id: None,
            model: None,
            learning: None,
        };
        let err = session
            .structured_chat(vec![], &json!({}))
            .await
            .unwrap_err();
        assert!(err.contains("no provider available"), "got {err}");
    }

    /// Memorabilia extraction for one app never runs on another app's
    /// provider, even when that is the only one registered.
    #[tokio::test]
    async fn an_app_summarizer_never_falls_back_to_another_apps_provider() {
        let router = Arc::new(ProviderRouter::default());
        router.register_openai_owned(
            "theirs",
            ProviderConfig::default(),
            Some("notebook".into()),
        );
        let chain = chain(router, "session_model");
        let err = chain
            .structured_chat_for_app("kitty", None, vec![], &json!({}))
            .await
            .unwrap_err();
        assert!(err.contains("no summarizer fallback provider for kitty"), "got {err}");
        // Naming it as the default doesn't make it visible either.
        assert!(chain
            .structured_chat_for_app("kitty", Some("theirs"), vec![], &json!({}))
            .await
            .is_err());
    }

    /// With no local summarizer and `fallback: "off"`, both entry points must
    /// fail cleanly rather than panic or hang, and never touch the router.
    #[tokio::test]
    async fn fallback_off_fails_without_calling_any_provider() {
        let router = Arc::new(ProviderRouter::default());
        let chain = chain(router, "off");

        let err = chain
            .structured_chat_for_session(Some("nonexistent"), None, vec![], &json!({}))
            .await
            .unwrap_err();
        assert!(err.contains("fallback is disabled"), "got {err}");

        let err = StructuredChat::structured_chat(&chain, vec![], &json!({}))
            .await
            .unwrap_err();
        assert!(err.contains("fallback is disabled"), "got {err}");
    }

    /// `session_model` against an unknown provider id must fail with a
    /// specific, actionable message — not a generic "no provider" error that
    /// leaves no clue which of possibly several providers was meant.
    #[tokio::test]
    async fn session_model_reports_which_provider_failed() {
        let router = Arc::new(ProviderRouter::default());
        let chain = chain(router, "session_model");
        let err = chain
            .structured_chat_for_session(Some("does-not-exist"), None, vec![], &json!({}))
            .await
            .unwrap_err();
        assert!(err.contains("does-not-exist"), "got {err}");
    }

    /// A session whose provider genuinely can't be resolved (rather than one
    /// that resolved to something unreachable) must produce a distinct,
    /// specific error — and must not have skipped the local attempt to get
    /// there (there's nothing to assert on the local side without the
    /// feature, but this pins the message so a future refactor can't
    /// silently swap in a generic router error instead).
    #[tokio::test]
    async fn a_session_with_no_resolvable_provider_reports_it_specifically() {
        let router = Arc::new(ProviderRouter::default());
        let chain = chain(router, "session_model");
        let err = chain
            .structured_chat_for_session(None, None, vec![], &json!({}))
            .await
            .unwrap_err();
        assert!(err.contains("no provider available"), "got {err}");
    }

    /// The sessionless path must fail distinctly when there is no default
    /// provider to resolve at all (a fresh daemon with none registered) —
    /// this exercises `resolve_provider` rather than `chat_completion`.
    #[tokio::test]
    async fn sessionless_fallback_fails_when_no_default_provider_exists() {
        let router = Arc::new(ProviderRouter::default());
        let chain = chain(router, "session_model");
        let err = StructuredChat::structured_chat(&chain, vec![], &json!({}))
            .await
            .unwrap_err();
        assert!(err.contains("no summarizer fallback provider"), "got {err}");
    }

    /// `via_router` must actually reach a registered provider — this is the
    /// regression guard for the whole point of the rewrite: no Ollama-native
    /// client anywhere in the path, just the same router every chat turn uses.
    #[tokio::test]
    async fn via_router_reaches_a_registered_provider() {
        let mut server = mockito::Server::new_async().await;
        // OpenAI-compatible providers stream SSE, not a single JSON body —
        // even the daemon's own "non-streaming" request still gets parsed as
        // an SSE response, so the mock must speak that shape.
        let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"{\\\"ok\\\":true}\"}}]}\n\n\
                   data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n\
                   data: [DONE]\n\n";
        let _m = server
            .mock("POST", "/v1/chat/completions")
            .with_status(200)
            .with_header("content-type", "text/event-stream")
            .with_body(sse)
            .create_async()
            .await;

        let router = Arc::new(ProviderRouter::default());
        router.register_openai(
            "p1",
            ProviderConfig {
                provider_type: "custom_openai".into(),
                base_url: server.url(),
                ..Default::default()
            },
        );
        let chain = chain(router, "session_model");

        let v = chain
            .structured_chat_for_session(
                Some("p1"),
                None,
                vec![json!({"role":"user","content":"hi"})],
                &json!({}),
            )
            .await
            .expect("the mocked provider must be reachable and its JSON extracted");
        assert_eq!(v, json!({"ok": true}));
    }

    /// A chosen learning model is used; when it fails, learning falls back to
    /// the chat's own provider instead of stopping.
    #[tokio::test]
    async fn learning_uses_the_chosen_model_and_falls_back_when_it_fails() {
        let mut ok = mockito::Server::new_async().await;
        let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"{\\\"from\\\":\\\"MARK\\\"}\"}}]}

                   data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}

                   data: [DONE]

";
        let _m = ok
            .mock("POST", "/v1/chat/completions")
            .with_status(200)
            .with_header("content-type", "text/event-stream")
            .with_body(sse.replace("MARK", "chosen"))
            .create_async()
            .await;
        let mut chat = mockito::Server::new_async().await;
        let _c = chat
            .mock("POST", "/v1/chat/completions")
            .with_status(200)
            .with_header("content-type", "text/event-stream")
            .with_body(sse.replace("MARK", "chat"))
            .create_async()
            .await;
        let router = Arc::new(ProviderRouter::default());
        for (id, url) in [("chosen", ok.url()), ("chat", chat.url()), ("broken", "http://127.0.0.1:9".into())] {
            router.register_openai(
                id,
                ProviderConfig {
                    provider_type: "custom_openai".into(),
                    base_url: url,
                    ..Default::default()
                },
            );
        }
        let chain = chain(router, "session_model");
        let msgs = vec![json!({"role":"user","content":"hi"})];
        let pick = |id: &str| LearningModel::Provider { provider_id: id.into(), model: None };

        let v = chain
            .structured_chat_learning(&pick("chosen"), Some("chat"), None, msgs.clone(), &json!({}), true)
            .await
            .unwrap();
        assert_eq!(v, json!({"from": "chosen"}));

        let v = chain
            .structured_chat_learning(&pick("broken"), Some("chat"), None, msgs.clone(), &json!({}), true)
            .await
            .unwrap();
        assert_eq!(v, json!({"from": "chat"}), "a failed choice falls back");

        let v = chain
            .structured_chat_learning(&LearningModel::Chat, Some("chat"), None, msgs, &json!({}), true)
            .await
            .unwrap();
        assert_eq!(v, json!({"from": "chat"}));
    }

    /// A local model that never answers, and notices when its caller goes.
    struct Endless(Arc<std::sync::atomic::AtomicBool>);

    #[async_trait::async_trait]
    impl StructuredChat for Endless {
        async fn structured_chat(&self, _: Vec<Value>, _: &Value) -> Result<Value, String> {
            struct OnDrop(Arc<std::sync::atomic::AtomicBool>);
            impl Drop for OnDrop {
                fn drop(&mut self) {
                    self.0.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            }
            let _dropped = OnDrop(self.0.clone());
            std::future::pending().await
        }
    }

    #[tokio::test(start_paused = true)]
    async fn learning_on_the_local_model_stops_when_the_user_returns() {
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let began = tokio::time::Instant::now();
        // Away for ten minutes; input arrives five seconds in.
        let chain = SummarizerChain::new(
            Some(Arc::new(Endless(dropped.clone()))),
            Arc::new(ProviderRouter::new(crate::config::CacheConfig::default())),
            SummarizerConfig::default(),
        )
        .with_idle_clock(move || {
            Some(if began.elapsed() < std::time::Duration::from_secs(5) {
                std::time::Duration::from_secs(600)
            } else {
                std::time::Duration::ZERO
            })
        });
        let err = chain
            .structured_chat_learning(&LearningModel::Auto, Some("chat"), None, vec![], &json!({}), true)
            .await
            .unwrap_err();
        // Not handed to the provider, and both engines read it as "not now".
        assert_eq!(err, YIELDED_TO_USER);
        assert!(memorabilia::traits::is_yield(&err));
        assert!(adaptive_pathway::traits::is_yield(&err));
        assert!(dropped.load(std::sync::atomic::Ordering::SeqCst), "the local call was not dropped");
        assert!(began.elapsed() < std::time::Duration::from_secs(8));
    }

    /// Work the user is waiting for, or started while they were there, is
    /// not cut off because they are there.
    #[tokio::test(start_paused = true)]
    async fn a_local_call_begun_with_the_user_present_runs_through() {
        struct Slow;
        #[async_trait::async_trait]
        impl StructuredChat for Slow {
            async fn structured_chat(&self, _: Vec<Value>, _: &Value) -> Result<Value, String> {
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                Ok(json!({"ok": true}))
            }
        }
        let chain = SummarizerChain::new(
            Some(Arc::new(Slow)),
            Arc::new(ProviderRouter::new(crate::config::CacheConfig::default())),
            SummarizerConfig::default(),
        )
        .with_idle_clock(|| Some(std::time::Duration::ZERO));
        let v = chain
            .structured_chat_learning(&LearningModel::Auto, None, None, vec![], &json!({}), true)
            .await;
        assert_eq!(v, Ok(json!({"ok": true})));
    }

    /// #13: a runaway summarizer stream (output far past the 1024-token
    /// request) must trip the char ceiling and fail early instead of
    /// accumulating without bound.
    #[tokio::test]
    async fn collect_text_caps_runaway_output_at_the_char_ceiling() {
        use crate::provider::base::Delta;
        let runaway = "x".repeat(MAX_SUMMARIZER_TEXT_CHARS + 1);
        let stream: std::pin::Pin<Box<dyn futures::Stream<Item = Delta> + Send>> =
            Box::pin(futures::stream::iter(vec![Delta {
                reasoning_blocks: None,
                role: "assistant".into(),
                content: Some(runaway),
                reasoning: None,
                tool_calls: None,
                finish_reason: None,
                usage: None,
                error_type: None,
            }]));
        let err = collect_text(stream).await.unwrap_err();
        assert!(err.contains("ceiling"), "got {err}");
    }

    /// #13: ordinary (below-ceiling) output passes through unchanged, and an
    /// empty stream still surfaces the provider's `error_type` (or the
    /// generic no-content message) as before.
    #[tokio::test]
    async fn collect_text_passes_normal_output_and_reports_empty_streams() {
        use crate::provider::base::Delta;
        fn delta(content: Option<&str>, error_type: Option<&str>) -> Delta {
            Delta {
                reasoning_blocks: None,
                role: "assistant".into(),
                content: content.map(|s| s.to_string()),
                reasoning: None,
                tool_calls: None,
                finish_reason: None,
                usage: None,
                error_type: error_type.map(|s| s.to_string()),
            }
        }
        let stream: std::pin::Pin<Box<dyn futures::Stream<Item = Delta> + Send>> = Box::pin(
            futures::stream::iter(vec![delta(Some("{\"ok\":true}"), None)]),
        );
        assert_eq!(collect_text(stream).await.unwrap(), "{\"ok\":true}");

        let stream: std::pin::Pin<Box<dyn futures::Stream<Item = Delta> + Send>> =
            Box::pin(futures::stream::iter(vec![delta(None, Some("request"))]));
        assert_eq!(collect_text(stream).await.unwrap_err(), "request");
    }

    #[test]
    fn schema_rejection_classifier_only_retries_schema_errors() {
        assert!(is_schema_rejection_error("HTTP 400: invalid response_format"));
        assert!(is_schema_rejection_error("json_schema is unsupported by model"));
        assert!(is_schema_rejection_error("422 Unprocessable Entity: output_config"));
        assert!(!is_schema_rejection_error("HTTP 401 unauthorized"));
        assert!(!is_schema_rejection_error("HTTP 429 rate limit exceeded"));
        assert!(!is_schema_rejection_error("request timed out after 30s"));
    }
}
