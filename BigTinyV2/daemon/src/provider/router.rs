use super::base::Delta;
use super::queue::{Priority, ProviderQueue, QueuePermit};
use dashmap::DashMap;
use futures::Stream;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Instant;

use super::anthropic::AnthropicProvider;
use super::base::{HealthStatus, Provider, SamplingParams};
use super::openai_compat::OpenAICompatibleProvider;
use super::sampling;
use super::schema::{directive_for, directive_for_adaptive_anthropic, ResponseSpec};
use crate::config::{CacheConfig, ProviderConfig};
use crate::error::ProviderError;
use crate::network::TailscaleClient;
use crate::storage::providers::ProviderRow;

struct ProviderEntry {
    /// `Arc` rather than `Box` so an awaited network call (`chat_completion`,
    /// `discover_models`, `check_health`) can clone the handle out, drop the
    /// DashMap guard, and only then `.await` — a `Box` can't be shared, so
    /// the guard used to be held across the whole request.
    provider: Arc<dyn Provider>,
    health: HealthStatus,
    health_checked_at: Instant,
    /// This provider's own `-np`/`--parallel` slot count, when set — see
    /// `ProviderConfig::parallel_slots`'s doc comment.
    parallel_slots: Option<u32>,
    /// How many chat completions may be in flight against this provider at
    /// once — `parallel_slots`, or `default_concurrency` for its dialect.
    /// Resolved at registration so `chat_completion` never has to reason
    /// about dialects.
    concurrency: u32,
    /// Already resolved at registration time: the profile's configured
    /// overrides merged onto `sampling::defaults_for` — see that function's
    /// doc comment for why self-hosted providers get a non-empty floor and
    /// hosted ones don't.
    sampling: SamplingParams,
    /// Per-provider override for BigTiny's context-window budgeting,
    /// overriding the daemon-wide `token_management.max_context_tokens` for
    /// sessions on this provider — see `ProviderConfig::context_length`.
    context_length: Option<i32>,
    /// See `ProviderConfig::pricing`.
    pricing: Option<crate::config::Pricing>,
    /// See `ProviderConfig::vision`.
    vision: Option<bool>,
    /// See `ProviderConfig::access`.
    access: Option<bigtiny2_protocol::AccessPolicy>,
    /// Tiebreaker *within* one app's visible set — lower wins.
    ///
    /// In V1 this was the whole selection mechanism, and it was daemon-global:
    /// expressing "use this one" meant demoting every other row to 100, which
    /// is why Kitty's `sync_active_provider` rewrote rows it did not own. Here
    /// the primary answer is the app's own `default_provider_id`, and this only
    /// breaks ties among what remains.
    fallback_priority: i32,
    /// Owning app, or `None` for the shared pool every app can see.
    app_id: Option<String>,
    /// Whether `concurrency` was configured, probed, or guessed.
    slots_source: super::slots::SlotsSource,
    /// Kept for the slot probe, which needs to know *what* to ask and
    /// where. The `Provider` trait exposes neither, and widening it for
    /// one caller would be the larger change.
    dialect: String,
    /// Delegate-host hints. `subagent_role` is the user's own statement; the
    /// other two are folded by Kitty from its OpenRouter catalog and are
    /// commonly `None`. See `agent::subagent_pick`.
    subagent_role: Option<String>,
    cost_tier: Option<String>,
    capability_rank: Option<i32>,
    base_url: String,
    /// The reasoning level a delegate hosted here runs at — see
    /// `ProviderConfig::delegate_effort`.
    delegate_effort: Option<String>,
    /// A hosted service rather than a server the user runs — see
    /// `ProviderConfig::hosted`. Decides the slot default, and tells the
    /// subagent picker there is no single KV slot to share.
    hosted: bool,
    /// An Anthropic model on adaptive thinking (`anthropic_thinking:
    /// "adaptive"`), whose structured answers go through
    /// `output_config.format` because it rejects a forced `tool_choice`.
    anthropic_adaptive: bool,
}

const HEALTH_TTL_SECS: u64 = 30;

/// Chat completions allowed in flight at once against a provider whose
/// `parallel_slots` is unset.
///
/// One for anything self-hosted. A llama-server or LM Studio built without
/// `--parallel` serves exactly one request at a time; a second arrives, waits
/// behind the first with no response headers, and dies at the 30s header
/// timeout — while the abandoned request keeps generating server-side. Being
/// wrong in the other direction merely queues a request that could have run
/// concurrently, so 1 is the safe default and `parallel_slots` is how a user
/// with `--parallel 4` says so.
///
/// "Self-hosted" is decided by where the endpoint is, not only by its dialect:
/// a hosted OpenAI-compatible API saved as `custom_openai` (the reported case
/// was Alibaba's DashScope `compatible-mode/v1`) is built for concurrency, and
/// one slot there ran a chat and every delegate it started one at a time.
/// `local` is always the user's own machine.
fn default_concurrency(dialect: &str, hosted: bool) -> u32 {
    match dialect {
        "local" => 1,
        "custom_openai" | "ollama" if !hosted => 1,
        // Hosted APIs are built for concurrency; a low cap here would
        // needlessly serialize multiple chat windows.
        _ => 8,
    }
}

/// Whether `config` is a hosted endpoint: the client's statement when it made
/// one (`hosted` on the provider blob), else classified from the base URL.
fn is_hosted(config: &ProviderConfig) -> bool {
    config
        .hosted
        .unwrap_or_else(|| crate::network::is_hosted_endpoint(&config.base_url))
}

/// A `Delta` stream that holds its provider's concurrency permit until the
/// stream itself is dropped.
///
/// The permit must outlive the *whole* response, not just the request:
/// releasing it when headers arrive would free the slot while the server is
/// still generating, which is precisely the overlap this gate exists to
/// prevent.
/// What `GET /api/providers` reports about a provider's queue, so a client
/// can pace itself instead of firing blind.
#[derive(Debug, Clone, serde::Serialize)]
pub struct QueueStats {
    pub concurrency: u32,
    /// `configured` | `probed` | `default` -- lets an operator tell a
    /// measured slot count from a guess.
    pub slots_source: super::slots::SlotsSource,
    pub in_flight: u32,
    pub queue_depth: usize,
    /// This caller's own waiters -- distinct from `queue_depth`, so an app can
    /// tell "the endpoint is busy" from "*I* have a backlog".
    pub my_queue_depth: usize,
}

struct PermitStream {
    inner: Pin<Box<dyn Stream<Item = Delta> + Send>>,
    _permit: QueuePermit,
}

impl Stream for PermitStream {
    type Item = Delta;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Delta>> {
        // Both fields are `Unpin`, so projecting through `get_mut` is safe.
        self.get_mut().inner.as_mut().poll_next(cx)
    }
}

/// A turn in progress on a provider: see [`ProviderRouter::begin_turn`].
pub struct TurnGuard(Arc<tokio::sync::watch::Sender<usize>>);

impl Drop for TurnGuard {
    fn drop(&mut self) {
        self.0.send_modify(|n| *n = n.saturating_sub(1));
    }
}

pub struct ProviderRouter {
    providers: DashMap<String, ProviderEntry>,
    /// Per-provider admission queues, `provider id -> queue`.
    ///
    /// Replaces V1's `(limit, Semaphore)` pair. A semaphore is FIFO, which is
    /// correct for one client and a starvation bug for several: against a
    /// one-slot endpoint, an app that queues fifty turns puts fifty entries in
    /// front of the next interactive message. `ProviderQueue` serves apps
    /// round-robin instead, so the wait is bounded by the app count rather
    /// than the queue depth.
    ///
    /// Deliberately NOT a field on `ProviderEntry`: `register_from_row` runs on
    /// every provider PATCH and re-`insert`s the entry wholesale, which would
    /// swap the queue out from under everything waiting on it. Keyed
    /// separately, the queue survives re-registration.
    queues: DashMap<String, Arc<ProviderQueue>>,
    /// Shared across every registered provider so the peer cache (and the
    /// "Tailscale unreachable" warn-once) is discovered/logged at most once
    /// per daemon run, not once per provider.
    tailscale: Arc<TailscaleClient>,
    /// Prompt-cache-affecting behavior (slot pinning, Anthropic
    /// `cache_control`) — see `prompt_determinism.md`. Cloned into every
    /// registered provider the same way `tailscale` is.
    cache: CacheConfig,
    /// Per provider, bumped whenever an interactive request is about to go
    /// to a one-slot server: preemptible background calls in flight there
    /// watch it and give the slot up (see [`Self::preempt_signal`]).
    preempt: DashMap<String, tokio::sync::watch::Sender<u64>>,
    /// How many turns are running on each provider (see [`Self::begin_turn`]).
    turns: DashMap<String, Arc<tokio::sync::watch::Sender<usize>>>,
    /// Each model's token counts against ours. Here because a turn's loop is
    /// built per turn, and what a reply taught has to outlive it.
    pub calibration: crate::agent::calibration::Calibration,
    /// What a changed tool list costs on each model. Here for the same reason.
    pub cache_costs: super::cache_cost::CacheCosts,
}

impl ProviderRouter {
    /// A receiver that changes when an interactive request needs this
    /// provider's only slot. Background work that can be re-run later (titles,
    /// learning, routine compaction, extraction) selects on it and drops its
    /// request, which closes the connection and frees the slot; otherwise a
    /// summarizer call for another chat could hold the slot for minutes while
    /// the user waited.
    pub fn preempt_signal(&self, provider_id: &str) -> tokio::sync::watch::Receiver<u64> {
        self.preempt
            .entry(provider_id.to_string())
            .or_insert_with(|| tokio::sync::watch::channel(0).0)
            .subscribe()
    }

    /// Whether this provider answers one request at a time.
    fn one_at_a_time(&self, provider_id: &str) -> bool {
        self.providers
            .get(provider_id)
            .is_some_and(|e| e.concurrency == 1)
    }

    /// Mark a turn as running on `provider_id` until the guard is dropped.
    pub fn begin_turn(&self, provider_id: &str) -> TurnGuard {
        let turns = self
            .turns
            .entry(provider_id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::watch::channel(0).0))
            .clone();
        turns.send_modify(|n| *n += 1);
        TurnGuard(turns)
    }

    /// Wait until no turn is running on `provider_id`, if it answers one
    /// request at a time. A turn is many calls with tools running between
    /// them, and background work let in there takes the server from the user
    /// and pushes the chat's prompt out of its cache. Anywhere else, and after
    /// `limit`, it returns at once.
    pub async fn wait_for_turns(&self, provider_id: &str, limit: std::time::Duration) {
        if !self.one_at_a_time(provider_id) {
            return;
        }
        let Some(mut running) = self.turns.get(provider_id).map(|t| t.subscribe()) else {
            return;
        };
        let _ = tokio::time::timeout(limit, running.wait_for(|n| *n == 0)).await;
    }

    /// Tell preemptible background calls on `provider_id` to yield, when the
    /// provider serves one request at a time.
    fn signal_interactive(&self, provider_id: &str) {
        if !self.one_at_a_time(provider_id) {
            return;
        }
        if let Some(tx) = self.preempt.get(provider_id) {
            tx.send_modify(|n| *n = n.wrapping_add(1));
        }
    }

    pub fn new(cache: CacheConfig) -> Self {
        Self {
            providers: DashMap::new(),
            queues: DashMap::new(),
            preempt: DashMap::new(),
            turns: DashMap::new(),
            calibration: Default::default(),
            cache_costs: Default::default(),
            tailscale: Arc::new(TailscaleClient::new()),
            cache,
        }
    }

    /// Resolve the entry's cached `sampling`/`parallel_slots`/`context_length`
    /// from a `ProviderConfig` before it's moved into the concrete provider
    /// constructor — shared by `register_openai`/`register_anthropic` so
    /// both stay in sync.
    fn resolved_fields(
        config: &ProviderConfig,
    ) -> (Option<u32>, u32, SamplingParams, Option<i32>, i32) {
        let configured = SamplingParams {
            temperature: config.temperature,
            top_p: config.top_p,
            top_k: config.top_k,
            min_p: config.min_p,
            presence_penalty: config.presence_penalty,
            frequency_penalty: config.frequency_penalty,
            // Not a provider setting — the agent loop sets it per run.
            reasoning_max_tokens: None,
            max_tokens: config.max_tokens,
            // Effort is a per-turn request applied by the agent loop, never a
            // provider-config default — there's nothing to resolve here.
            effort: None,
            no_tool_calls: false,
            session_key: None,
            own_reasoning: false,
        };
        let resolved_sampling = sampling::resolve(
            &config.provider_type,
            &config.model,
            &configured,
            config.context_length,
        );
        let concurrency = config
            .parallel_slots
            .filter(|&n| n > 0)
            .unwrap_or_else(|| default_concurrency(&config.provider_type, is_hosted(config)));
        (
            config.parallel_slots,
            concurrency,
            resolved_sampling,
            config.context_length,
            config.fallback_priority,
        )
    }

    pub fn register_openai(&self, provider_id: &str, config: ProviderConfig) {
        self.register_openai_owned(provider_id, config, None)
    }

    /// As [`Self::register_openai`], but recording which app owns the row
    /// (`None` = the shared pool). Ownership decides *visibility* only; the
    /// connection itself is cached once and reused across apps.
    pub fn register_openai_owned(
        &self,
        provider_id: &str,
        config: ProviderConfig,
        app_id: Option<String>,
    ) {
        let (parallel_slots, concurrency, resolved_sampling, context_length, fallback_priority) =
            Self::resolved_fields(&config);
        let slots_source = if parallel_slots.is_some() {
            super::slots::SlotsSource::Configured
        } else {
            super::slots::SlotsSource::Default
        };
        let dialect = config.provider_type.clone();
        let base_url = config.base_url.clone();
        let subagent_role = config.subagent_role.clone();
        let cost_tier = config.cost_tier.clone();
        let capability_rank = config.capability_rank;
        let delegate_effort = config.delegate_effort.clone();
        let hosted = is_hosted(&config);
        let pricing = config.pricing;
        let vision = config.vision;
        let access = config.access.clone();
        let p: Arc<dyn Provider> = Arc::new(OpenAICompatibleProvider::new(
            provider_id,
            config,
            self.tailscale.clone(),
        ));
        self.providers.insert(
            provider_id.to_string(),
            ProviderEntry {
                provider: p,
                health: HealthStatus {
                    status: "disconnected".into(),
                    latency_ms: None,
                    error: None,
                },
                health_checked_at: Instant::now(),
                parallel_slots,
                concurrency,
                sampling: resolved_sampling,
                context_length,
                pricing,
                vision,
                access,
                fallback_priority,
                app_id,
                slots_source,
                dialect,
                base_url,
                subagent_role,
                cost_tier,
                capability_rank,
                delegate_effort,
                hosted,
                anthropic_adaptive: false,
            },
        );
    }

    pub fn register_anthropic(&self, provider_id: &str, config: ProviderConfig) {
        self.register_anthropic_owned(provider_id, config, None)
    }

    /// As [`Self::register_anthropic`], but recording which app owns the row
    /// (`None` = the shared pool). Ownership decides *visibility* only; the
    /// connection itself is cached once and reused across apps.
    pub fn register_anthropic_owned(
        &self,
        provider_id: &str,
        config: ProviderConfig,
        app_id: Option<String>,
    ) {
        let (parallel_slots, concurrency, resolved_sampling, context_length, fallback_priority) =
            Self::resolved_fields(&config);
        let slots_source = if parallel_slots.is_some() {
            super::slots::SlotsSource::Configured
        } else {
            super::slots::SlotsSource::Default
        };
        let dialect = config.provider_type.clone();
        let base_url = config.base_url.clone();
        let subagent_role = config.subagent_role.clone();
        let cost_tier = config.cost_tier.clone();
        let capability_rank = config.capability_rank;
        let delegate_effort = config.delegate_effort.clone();
        let hosted = is_hosted(&config);
        let pricing = config.pricing;
        let vision = config.vision;
        let access = config.access.clone();
        let anthropic_adaptive = config.anthropic_thinking.as_deref() == Some("adaptive");
        let p: Arc<dyn Provider> = Arc::new(AnthropicProvider::new(
            provider_id,
            config,
            self.tailscale.clone(),
            self.cache.clone(),
        ));
        self.providers.insert(
            provider_id.to_string(),
            ProviderEntry {
                provider: p,
                health: HealthStatus {
                    status: "disconnected".into(),
                    latency_ms: None,
                    error: None,
                },
                health_checked_at: Instant::now(),
                parallel_slots,
                concurrency,
                sampling: resolved_sampling,
                context_length,
                pricing,
                vision,
                access,
                fallback_priority,
                app_id,
                slots_source,
                dialect,
                base_url,
                subagent_role,
                cost_tier,
                capability_rank,
                delegate_effort,
                hosted,
                anthropic_adaptive,
            },
        );
    }

    pub fn unregister(&self, provider_id: &str) {
        self.providers.remove(provider_id);
    }

    /// Force a provider's cached health, so selection policy can be tested
    /// without standing up real endpoints (the real setter is
    /// `check_all_health`, which needs live HTTP).
    #[cfg(test)]
    fn set_health_for_test(&self, provider_id: &str, status: &str) {
        if let Some(mut entry) = self.providers.get_mut(provider_id) {
            entry.health.status = status.into();
        }
    }

    /// Register (or refresh) a provider from its DB row — the `config` JSON
    /// blob is where `api_key`/`model` live (the `providers` table has no
    /// dedicated columns for either). Shared by startup's `load_providers`
    /// and the `/api/providers` create/update routes so both stay in sync.
    pub fn register_from_row(&self, row: &ProviderRow) {
        let config_json: serde_json::Value = row
            .config
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_else(|| serde_json::json!({}));

        // `row.provider_type` is the DB column, constrained by a CHECK to
        // `('openai_compat', 'anthropic')` — it only ever distinguishes the
        // wire *format*, not the dialect. Kitty collapses `ollama`/
        // `openai`/`openrouter`/`custom_openai` all into `openai_compat`
        // before it ever reaches this row (`bigtiny_provider_target`), so
        // that column can't tell a self-hosted llama-server/Ollama endpoint
        // apart from hosted OpenAI/OpenRouter — which matters here because
        // `sampling::defaults_for` and the `top_k`/`min_p` wire gate in
        // `openai_compat.rs` both need exactly that distinction. `Kitty`
        // (and any other caller who cares) instead stores the granular type
        // in the unconstrained `config` JSON blob as `provider_dialect`;
        // fall back to the DB column when it's absent (BigTiny used
        // directly, with no Kitty in front of it).
        let provider_dialect = config_json
            .get("provider_dialect")
            .and_then(|v| v.as_str())
            .map(String::from)
            .unwrap_or_else(|| row.provider_type.clone());

        let runtime_config = ProviderConfig {
            name: row.name.clone(),
            provider_type: provider_dialect,
            base_url: row.base_url.clone(),
            api_key: config_json
                .get("api_key")
                .and_then(|v| v.as_str())
                .map(crate::crypto::decrypt)
                .unwrap_or_default(),
            fallback_priority: row.fallback_priority,
            model: config_json
                .get("model")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            parallel_slots: config_json
                .get("parallel_slots")
                .and_then(|v| v.as_u64())
                .map(|v| v as u32),
            // Read out of the same unconstrained blob as `parallel_slots` and
            // `provider_dialect`: these are Kitty's to write, and a daemon used
            // without it simply gets `None` and falls back to the native
            // signals, which carry every important part of the decision anyway.
            subagent_role: config_json
                .get("subagent_role")
                .and_then(|v| v.as_str())
                .map(String::from),
            cost_tier: config_json
                .get("cost_tier")
                .and_then(|v| v.as_str())
                .map(String::from),
            capability_rank: config_json
                .get("capability_rank")
                .and_then(|v| v.as_i64())
                .map(|v| v as i32),
            temperature: config_json.get("temperature").and_then(|v| v.as_f64()),
            top_p: config_json.get("top_p").and_then(|v| v.as_f64()),
            top_k: config_json
                .get("top_k")
                .and_then(|v| v.as_i64())
                .map(|v| v as i32),
            min_p: config_json.get("min_p").and_then(|v| v.as_f64()),
            presence_penalty: config_json.get("presence_penalty").and_then(|v| v.as_f64()),
            frequency_penalty: config_json
                .get("frequency_penalty")
                .and_then(|v| v.as_f64()),
            max_tokens: config_json
                .get("max_tokens")
                .and_then(|v| v.as_i64())
                .map(|v| v as i32),
            context_length: config_json
                .get("context_length")
                .and_then(|v| v.as_i64())
                .map(|v| v as i32),
            idle_timeout_secs: config_json
                .get("idle_timeout_secs")
                .and_then(|v| v.as_f64()),
            // See `ProviderConfig::experimental_prefill`'s doc comment --
            // an explicit user opt-in, off by default.
            experimental_prefill: config_json
                .get("experimental_prefill")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            // Only an explicit `false` marks a provider tool-less; absent
            // means it can call tools.
            tools_unsupported: config_json.get("supports_tools").and_then(|v| v.as_bool())
                == Some(false),
            anthropic_thinking: config_json
                .get("anthropic_thinking")
                .and_then(|v| v.as_str())
                .map(String::from),
            delegate_effort: config_json
                .get("delegate_effort")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from),
            hosted: config_json.get("hosted").and_then(|v| v.as_bool()),
            echo_reasoning: config_json.get("echo_reasoning").and_then(|v| v.as_bool()),
            vision: config_json.get("vision").and_then(|v| v.as_bool()),
            access: config_json
                .get("access")
                .and_then(bigtiny2_protocol::AccessPolicy::from_value)
                // Always someone's: an answer saved without a scope would
                // count for every provider.
                .map(|mut p| {
                    p.scope.get_or_insert_with(|| row.id.clone());
                    p
                }),
            pricing: config_json
                .get("pricing")
                .and_then(|v| serde_json::from_value(v.clone()).ok()),
        };

        // Carry the row's owner into the registry. Registering as `None`
        // here would silently publish every private provider into the shared
        // pool the moment it was loaded from the database -- the DB would say
        // "app A's", the router would say "everyone's", and `is_visible_to`
        // trusts the router. Caught by
        // `tenancy::another_apps_provider_can_be_neither_read_patched_nor_deleted`.
        if row.provider_type == "anthropic" {
            self.register_anthropic_owned(&row.id, runtime_config, row.app_id.clone());
        } else {
            self.register_openai_owned(&row.id, runtime_config, row.app_id.clone());
        }
    }

    /// Register every provider persisted in the DB — mirrors Python's
    /// `ProviderRouter.load_providers()`, called once at daemon startup.
    pub async fn load_providers(
        &self,
        pool: &sqlx::SqlitePool,
    ) -> Result<(), crate::error::StorageError> {
        let rows = crate::storage::providers::list_providers(pool).await?;
        for row in &rows {
            self.register_from_row(row);
        }
        // Ask each endpoint what it can actually serve, concurrently and after
        // every provider is already registered and usable. A slow or
        // unreachable endpoint therefore delays nothing -- the probe only ever
        // improves on the guess.
        futures::future::join_all(rows.iter().map(|row| self.probe_slots(&row.id))).await;
        Ok(())
    }

    /// Get the provider ID to use.
    ///
    /// An explicitly requested `preferred_id` that is registered is returned
    /// **unconditionally**, healthy or not. This used to fall through to "any
    /// healthy provider" whenever the requested one wasn't marked healthy,
    /// which silently ran the turn against a completely different endpoint,
    /// model and API key — with no event, no log line, and nothing in the UI
    /// to say it had happened.
    ///
    /// That is much worse than it sounds, because `check_health` just GETs
    /// `{base_url}/v1/models`: OpenRouter serves that route publicly with no
    /// auth, so an OpenRouter profile with *no API key configured at all*
    /// reports `healthy`, while a self-hosted box that is merely offline (a
    /// sleeping Tailscale peer, say) reports `unhealthy`. The substitution
    /// therefore preferred the broken provider, and the turn died on a
    /// confusing `401 Missing Authentication header` from a provider the
    /// user never selected. A provider the user explicitly chose must fail
    /// loudly as itself instead.
    ///
    /// Cross-provider failover still exists — `agent::loop_` opts into it via
    /// `fallback.enabled` and calls this with `None` on retry, which is the
    /// one path that *should* look elsewhere.
    ///
    /// With no preference, selection is ordered by `fallback_priority`
    /// (ascending, healthy first, ties broken by id) rather than by DashMap
    /// iteration order, which is arbitrary and varies run to run. Kitty has
    /// always assumed this: `sync_active_provider` promotes the active
    /// profile to priority 1 and demotes every other to 100 specifically to
    /// express "use this one" — an intent the router previously ignored
    /// outright.
    /// Whether `app_id` may use `provider_id` -- its own, or the shared pool.
    pub fn is_visible_to(&self, provider_id: &str, app_id: &str) -> bool {
        self.providers
            .get(provider_id)
            .map(|e| match &e.app_id {
                None => true,
                Some(owner) => owner == app_id,
            })
            .unwrap_or(false)
    }

    /// Resolve which provider a turn should use, for a specific app.
    ///
    /// This replaces V1's daemon-global selection. The order is:
    ///
    /// 1. an explicitly requested provider -- returned unconditionally,
    ///    healthy or not, *provided the app can see it*. A pinned provider must
    ///    fail loudly as itself rather than silently substituting another (see
    ///    [`Self::get_provider_id`] for the failure that motivated this).
    /// 2. the app's own `default_provider_id`, when it is still visible and
    ///    registered.
    /// 3. the healthiest remaining provider the app can see.
    ///
    /// A provider owned by *another* app is treated exactly as one that does
    /// not exist -- no fallback, no warning naming it. Anything else would let
    /// one app's traffic silently run through another app's credentials and
    /// billing account.
    pub fn resolve_provider_for_app(
        &self,
        app_id: &str,
        preferred_id: Option<&str>,
        app_default: Option<&str>,
    ) -> Result<String, ProviderError> {
        if let Some(id) = preferred_id {
            if self.is_visible_to(id, app_id) {
                return Ok(id.to_string());
            }
            tracing::warn!(
                pinned_provider = id,
                app_id,
                "pinned provider is not registered or not visible to this app;                  falling back to this app's own providers"
            );
        }

        if let Some(id) = app_default {
            if self.is_visible_to(id, app_id) {
                return Ok(id.to_string());
            }
            tracing::warn!(
                default_provider = id,
                app_id,
                "app's default provider is not registered; falling back"
            );
        }

        let mut candidates: Vec<(bool, i32, String)> = self
            .providers
            .iter()
            .filter(|e| match &e.app_id {
                None => true,
                Some(owner) => owner == app_id,
            })
            // Known-broken providers are excluded when nothing was explicitly
            // requested; `disconnected` (never probed) is not, or the first
            // turn after startup would fail before any probe ran.
            .filter(|e| e.health.status != "unhealthy")
            .map(|e| {
                (
                    e.health.status != "healthy",
                    e.fallback_priority,
                    e.key().clone(),
                )
            })
            .collect();
        candidates.sort();

        candidates
            .into_iter()
            .next()
            .map(|(_, _, id)| id)
            .ok_or_else(|| ProviderError::NoHealthyProvider {
                user_message: "No providers are configured or reachable for this app.".into(),
            })
    }

    pub fn get_provider_id(&self, preferred_id: Option<&str>) -> Result<String, ProviderError> {
        if let Some(id) = preferred_id {
            if self.providers.contains_key(id) {
                return Ok(id.to_string());
            }
            // A session pinned to a provider that isn't registered — fall
            // through to the health-sorted fallback below, but say so. Silent
            // here is what let a bad provider stamp run every turn on a
            // *different* engine (e.g. the in-process `local`) with no signal.
            tracing::warn!(
                pinned_provider = id,
                "session's pinned provider is not registered; falling back to another provider"
            );
        }

        let mut candidates: Vec<(bool, i32, String)> = self
            .providers
            .iter()
            // Known-broken providers are excluded outright when nothing was
            // explicitly requested: running a turn against an endpoint the
            // daemon already knows is down wastes the attempt budget and, for
            // a failing failover, doubles the latency of the eventual error.
            // `disconnected` (never probed yet — e.g. at daemon startup) is
            // NOT excluded; with all providers fresh, the first turn would
            // otherwise fail with `NoHealthyProvider` before any probe ran.
            .filter(|e| e.health.status != "unhealthy")
            .map(|e| {
                (
                    e.health.status != "healthy",
                    e.fallback_priority,
                    e.key().clone(),
                )
            })
            .collect();
        candidates.sort();

        candidates
            .into_iter()
            .next()
            .map(|(_, _, id)| id)
            .ok_or_else(|| ProviderError::NoHealthyProvider {
                user_message: "No providers are configured or reachable.".into(),
            })
    }

    /// Passive circuit breaker — called by the agent loop after a
    /// transport-class failure (`ProviderError::is_transport_error`: connect
    /// failure, header timeout, or a mid-stream drop surfacing as
    /// `error_type == "request"`). Marks the provider `unhealthy` with the
    /// failure reason and starts a cooldown (`health_checked_at = now`):
    /// `check_all_health` won't re-probe it for `HEALTH_TTL_SECS`, and
    /// unpinned selection filters it out in the meantime. The next probe
    /// after the cooldown flips it back to healthy if it recovered.
    ///
    /// `AuthFailed`/`InsufficientCredits`/`ContextExceeded` deliberately do
    /// NOT mark a provider down — a bad key or empty billing account says
    /// nothing about connectivity, and the failed-over provider would likely
    /// fail the same way.
    pub fn mark_unhealthy(&self, provider_id: &str, reason: &str) {
        if let Some(mut entry) = self.providers.get_mut(provider_id) {
            entry.health = HealthStatus {
                status: "unhealthy".into(),
                latency_ms: None,
                error: Some(reason.into()),
            };
            entry.health_checked_at = Instant::now();
        }
    }

    pub async fn check_all_health(&self) {
        // Collect which providers are due first (guards dropped), then probe
        // each one holding no shard lock — `iter_mut` used to hold each
        // shard's write lock across `check_health().await`, blocking the whole
        // map for the duration of every network call and stalling any
        // concurrent `chat_completion`.
        let due: Vec<(String, Arc<dyn Provider>)> = self
            .providers
            .iter()
            .filter(|e| {
                e.health_checked_at.elapsed().as_secs() >= HEALTH_TTL_SECS
                    || e.health.status == "disconnected"
            })
            .map(|e| (e.key().clone(), e.value().provider.clone()))
            .collect();

        // Probe all due providers CONCURRENTLY — probing serially let a single
        // stalled endpoint (up to its own timeout, often 30s+) gate the rest,
        // and `GET /api/status` calls this synchronously on every request, so
        // a daemon restart (all providers "disconnected" → all due) could
        // block the first status poll for N×timeout seconds.
        let results: Vec<(String, HealthStatus)> =
            futures::future::join_all(due.into_iter().map(|(id, provider)| async move {
                let status = provider.check_health().await;
                (id, status)
            }))
            .await;

        for (id, status) in results {
            if let Some(mut entry) = self.providers.get_mut(&id) {
                entry.health = status;
                entry.health_checked_at = Instant::now();
            }
        }
    }

    pub fn provider_ids(&self) -> Vec<String> {
        self.providers.iter().map(|e| e.key().clone()).collect()
    }

    /// Id + cached `HealthStatus` for every registered provider — used by
    /// `GET /api/status`, which previously reported only `{"id": id}` per
    /// provider despite `check_all_health` having just computed (or reused a
    /// cached) status for each one right before building the response.
    pub fn provider_health(&self) -> Vec<(String, HealthStatus)> {
        self.providers
            .iter()
            .map(|e| (e.key().clone(), e.value().health.clone()))
            .collect()
    }

    /// Check and refresh health for a single provider (bypasses the TTL
    /// cache), returning the fresh status. Used by `POST /api/providers/{id}/test`.
    pub async fn check_health(&self, provider_id: &str) -> Result<HealthStatus, ProviderError> {
        // Clone the provider handle out and drop the guard before the await —
        // the network call can take seconds and must not hold the shard lock.
        let provider = self
            .providers
            .get(provider_id)
            .ok_or_else(|| ProviderError::NoHealthyProvider {
                user_message: format!("Provider '{}' not found", provider_id),
            })?
            .provider
            .clone();
        let status = provider.check_health().await;
        if let Some(mut entry) = self.providers.get_mut(provider_id) {
            entry.health = status.clone();
            entry.health_checked_at = Instant::now();
        }
        Ok(status)
    }

    pub async fn discover_models(
        &self,
        provider_id: &str,
    ) -> Result<Vec<super::base::ModelInfo>, ProviderError> {
        let provider = self
            .providers
            .get(provider_id)
            .ok_or_else(|| ProviderError::NoHealthyProvider {
                user_message: format!("Provider '{}' not found", provider_id),
            })?
            .provider
            .clone();
        provider.discover_models().await
    }

    /// This provider's own configured `-np`/`--parallel` slot count, if set
    /// — see `ProviderConfig::parallel_slots`. `None` for an unknown
    /// provider id, same as an unconfigured one: no `id_slot` gets sent.
    pub fn parallel_slots(&self, provider_id: &str) -> Option<u32> {
        self.providers
            .get(provider_id)
            .and_then(|e| e.parallel_slots)
    }

    /// This provider's resolved sampling parameters (configured overrides
    /// merged onto its model-aware defaults at registration time — see
    /// `sampling::resolve`). `SamplingParams::default()` (all `None`, so
    /// nothing extra is sent) for an unknown provider id.
    pub fn sampling(&self, provider_id: &str) -> SamplingParams {
        self.providers
            .get(provider_id)
            .map(|e| e.sampling.clone())
            .unwrap_or_default()
    }

    /// The reasoning level a delegate hosted on this provider runs at, if the
    /// client stated one — see `ProviderConfig::delegate_effort`.
    pub fn delegate_effort(&self, provider_id: &str) -> Option<String> {
        self.providers
            .get(provider_id)
            .and_then(|e| e.delegate_effort.clone())
    }

    /// This provider's context-length override, if set — see
    /// `ProviderConfig::context_length`.
    pub fn context_length(&self, provider_id: &str) -> Option<i32> {
        self.providers
            .get(provider_id)
            .and_then(|e| e.context_length)
    }

    /// What this provider's model may do with the app's tools, if the app
    /// limits it: see `ProviderConfig::access`.
    pub fn access(&self, provider_id: &str) -> Option<bigtiny2_protocol::AccessPolicy> {
        self.providers.get(provider_id)?.access.clone()
    }

    /// Whether to offer this provider's model tools that return pictures.
    pub fn takes_images(&self, provider_id: &str) -> bool {
        self.providers
            .get(provider_id)
            .is_none_or(|e| e.vision != Some(false))
    }

    /// This provider's list price, when the app knows it.
    pub fn pricing(&self, provider_id: &str) -> Option<crate::config::Pricing> {
        self.providers.get(provider_id).and_then(|e| e.pricing)
    }

    /// Whether changing the tool list of a chat with a prompt this long would
    /// cost enough time or money to avoid (`provider::cache_cost`).
    pub fn tool_change_is_costly(&self, provider_id: &str, model: &str, prompt: i64) -> bool {
        let Some((hosted, pricing)) = self
            .providers
            .get(provider_id)
            .map(|e| (e.hosted, e.pricing))
        else {
            return false;
        };
        let saving = pricing
            .and_then(|p| Some(p.prompt - p.cache_read?))
            .unwrap_or(0.0);
        self.cache_costs
            .costly(provider_id, model, hosted, prompt, saving)
    }

    /// Whether this provider is a service rather than a server the user runs.
    pub fn is_hosted(&self, provider_id: &str) -> bool {
        self.providers.get(provider_id).is_some_and(|e| e.hosted)
    }

    /// Correct this provider's cached context length from ground truth.
    ///
    /// The only caller is the context-overflow path in the tool loop: when a
    /// provider rejects a request it reports its *own* view of the window
    /// (llama.cpp sends `n_ctx`), and that number outranks anything discovery
    /// guessed or a user typed into a profile. Without this, a provider whose
    /// configured `context_length` is too generous keeps budgeting against the
    /// wrong number and blows the window again on the very next turn.
    ///
    /// In-memory only — deliberately not written back to the DB profile, so a
    /// user's explicit setting is never silently rewritten under them; the
    /// correction lasts for this daemon's lifetime, which is what the valve
    /// needs. Ignores non-positive values.
    pub fn set_context_length(&self, provider_id: &str, context_length: i32) {
        if context_length <= 0 {
            return;
        }
        if let Some(mut entry) = self.providers.get_mut(provider_id) {
            entry.context_length = Some(context_length);
        }
    }

    /// Resolve model for a specific provider.
    pub fn resolve_model(&self, provider_id: &str, override_model: Option<&str>) -> String {
        if let Some(entry) = self.providers.get(provider_id) {
            entry.provider.resolve_model(override_model)
        } else {
            "unknown".to_string()
        }
    }

    /// See `Provider::supports_assistant_prefill`. `false` for an unknown
    /// provider id -- the safe default, same as the trait's own.
    pub fn supports_assistant_prefill(&self, provider_id: &str) -> bool {
        self.providers
            .get(provider_id)
            .map(|e| e.provider.supports_assistant_prefill())
            .unwrap_or(false)
    }

    /// See `Provider::supports_tools`. `true` for an unknown provider id,
    /// matching the trait default — assuming a provider *can* take tools is
    /// the recoverable guess (it errors visibly); assuming it can't would
    /// silently strip them from a provider that works fine.
    pub fn supports_tools(&self, provider_id: &str) -> bool {
        self.providers
            .get(provider_id)
            .map(|e| e.provider.supports_tools())
            .unwrap_or(true)
    }

    /// Call chat_completion on a specific provider.
    /// The concurrency gate for one provider, created on first use.
    ///
    /// Replaced when the configured limit changes, so editing `parallel_slots`
    /// takes effect without a daemon restart. Anything already holding a
    /// permit keeps it (its `Arc` outlives the map entry), so a limit change
    /// can briefly admit more than the new limit — acceptable for a rare,
    /// user-initiated event, and far better than ignoring the setting until
    /// restart.
    /// This provider's queue, created on first use at `concurrency`.
    ///
    /// An existing queue is reused even if `concurrency` has since changed, so
    /// a re-registration cannot strand callers already waiting on the old one.
    fn queue_for(&self, provider_id: &str, concurrency: u32) -> Arc<ProviderQueue> {
        self.queues
            .entry(provider_id.to_string())
            .or_insert_with(|| Arc::new(ProviderQueue::new(concurrency)))
            .clone()
    }

    /// Ask an endpoint how many parallel slots it really has, and adopt the
    /// answer.
    ///
    /// Run *after* registration rather than during it, so a slow or unreachable
    /// endpoint delays nothing: the provider is already usable at its guessed
    /// concurrency, and the probe only ever improves on that.
    ///
    /// A user-set `parallel_slots` is never overridden -- an explicit statement
    /// outranks a measurement.
    pub async fn probe_slots(&self, provider_id: &str) {
        let Some((dialect, base_url, already_configured)) =
            self.providers.get(provider_id).map(|e| {
                (
                    e.dialect.clone(),
                    e.base_url.clone(),
                    e.parallel_slots.is_some(),
                )
            })
        else {
            return;
        };
        if already_configured {
            return;
        }

        // One client for every probe, not one per probe. Each
        // `reqwest::Client` is its own connection pool and TLS session cache,
        // so building a fresh one per probe throws away the handshake with
        // the endpoint we are about to re-probe on the next health recovery.
        // Probes are infrequent, so this is tidiness more than throughput --
        // but it costs a `OnceLock`.
        static PROBE_CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
        let client = PROBE_CLIENT.get_or_init(reqwest::Client::new);
        let Some(found) = super::slots::probe(client, &base_url, &dialect).await else {
            return;
        };

        if let Some(mut entry) = self.providers.get_mut(provider_id) {
            if entry.concurrency == found {
                return;
            }
            tracing::info!(
                provider_id,
                from = entry.concurrency,
                to = found,
                "endpoint reported its parallel slot count"
            );
            entry.concurrency = found;
            entry.slots_source = super::slots::SlotsSource::Probed;
        }
        self.sync_queue_limit(provider_id).await;
    }

    /// Apply a provider's current concurrency to its live queue.
    ///
    /// Called after re-registration so editing `parallel_slots` takes effect
    /// without a restart. Adjusts in place rather than replacing the queue,
    /// which would strand anyone already waiting on it.
    pub async fn sync_queue_limit(&self, provider_id: &str) {
        let Some(concurrency) = self.providers.get(provider_id).map(|e| e.concurrency) else {
            return;
        };
        let queue = self.queue_for(provider_id, concurrency);
        queue.set_limit(concurrency).await;
    }

    /// `(provider, in_flight, limit, waiting)` for every provider with a
    /// queue, for the daemon's growth counters (`GET /api/admin/stats`).
    pub async fn all_queue_usage(&self) -> Vec<(String, u32, u32, usize)> {
        let queues: Vec<(String, Arc<ProviderQueue>)> = self
            .queues
            .iter()
            .map(|e| (e.key().clone(), e.value().clone()))
            .collect();
        let mut out = Vec::with_capacity(queues.len());
        for (id, q) in queues {
            out.push((id, q.in_flight().await, q.limit().await, q.queue_depth().await));
        }
        out.sort();
        out
    }

    /// A snapshot of one provider's queue, for `GET /api/providers`.
    pub async fn queue_stats(&self, provider_id: &str, app_id: &str) -> Option<QueueStats> {
        let q = self.queues.get(provider_id)?.clone();
        let slots_source = self
            .providers
            .get(provider_id)
            .map(|e| e.slots_source)
            .unwrap_or(super::slots::SlotsSource::Default);
        Some(QueueStats {
            concurrency: q.limit().await,
            slots_source,
            in_flight: q.in_flight().await,
            queue_depth: q.queue_depth().await,
            my_queue_depth: q.queue_depth_for(app_id).await,
        })
    }

    /// `app_id` and `priority` drive fair admission: every caller funnels
    /// through here -- the tool loop, its retry/failover attempts, and the
    /// three fire-and-forget turn-end tasks -- so the queue is enforced in one
    /// place rather than relying on each of them to remember.
    ///
    /// `response` is the caller's *intent* for the final answer. Mapping it to
    /// a wire shape happens here because this is the only layer that knows
    /// which dialect `provider_id` speaks — see `provider::schema`.
    #[allow(clippy::too_many_arguments)]
    pub async fn chat_completion(
        &self,
        provider_id: &str,
        messages: &[serde_json::Value],
        tools: Option<Vec<serde_json::Value>>,
        sampling: SamplingParams,
        model: Option<String>,
        id_slot: Option<i32>,
        app_id: &str,
        priority: Priority,
        response: &ResponseSpec,
    ) -> Result<Pin<Box<dyn Stream<Item = Delta> + Send>>, ProviderError> {
        // Clone the provider's Arc out, drop the DashMap guard, then await —
        // a chat completion can run for minutes and must never hold the shard
        // lock (which would block health checks and other completions).
        let (provider, concurrency, dialect, adaptive) = {
            let entry = self.providers.get(provider_id).ok_or_else(|| {
                ProviderError::NoHealthyProvider {
                    user_message: format!("Provider '{}' not found", provider_id),
                }
            })?;
            (
                entry.provider.clone(),
                entry.concurrency,
                entry.dialect.clone(),
                entry.anthropic_adaptive,
            )
        };
        let directive = if adaptive {
            directive_for_adaptive_anthropic(&response.mode, response.schema.as_ref())
        } else {
            directive_for(&dialect, &response.mode, response.schema.as_ref())
        };

        // Wait for a slot before sending anything. Every caller funnels
        // through here — the tool loop, its retry/failover attempts, and the
        // three fire-and-forget turn-end tasks — so the queue is enforced in
        // one place rather than relying on each of them to remember.
        if priority == Priority::Interactive {
            self.signal_interactive(provider_id);
        }
        let permit = self
            .queue_for(provider_id, concurrency)
            .acquire(app_id, priority)
            .await;

        // Strip daemon-internal bookkeeping before anything leaves the
        // process. One place, both dialects -- see `provider::wire`.
        let model = provider.resolve_model(model.as_deref());
        // The provider gets its own copy and converts it in place: this is
        // the only copy of the history a request makes.
        let outgoing = super::wire::prepare_for_wire(messages, provider_id, &model).into_owned();
        let inner = provider
            .chat_completion(outgoing, tools, sampling, Some(model), id_slot, directive)
            .await?;
        Ok(Box::pin(PermitStream {
            inner,
            _permit: permit,
        }))
    }

    /// Every provider that could host a delegate for `app_id`, as the pure
    /// picker wants them.
    ///
    /// A copy-out rather than exposing `ProviderEntry`: the policy in
    /// `agent::subagent_pick` is a security decision as much as a preference,
    /// and it is worth being unit-testable without a router, a database or a
    /// clock.
    pub fn subagent_candidates(
        &self,
        app_id: &str,
        parent_provider_id: Option<&str>,
    ) -> Vec<crate::agent::subagent_pick::Candidate> {
        self.providers
            .iter()
            .filter(|e| match &e.app_id {
                None => true,
                Some(owner) => owner == app_id,
            })
            .map(|e| crate::agent::subagent_pick::Candidate {
                provider_id: e.key().clone(),
                model: e.provider.resolve_model(None),
                dialect: e.dialect.clone(),
                // `disconnected` (never probed) counts as usable for the same
                // reason `resolve_provider_for_app` allows it: the first turn
                // after startup happens before any health probe has run.
                healthy: e.health.status != "unhealthy",
                supports_tools: e.provider.supports_tools(),
                concurrency: e.concurrency,
                concurrency_is_guess: e.slots_source == super::slots::SlotsSource::Default,
                hosted: e.hosted,
                context_length: e.context_length,
                subagent_role: e.subagent_role.clone(),
                cost_tier: e.cost_tier.clone(),
                capability_rank: e.capability_rank,
                fallback_priority: e.fallback_priority,
                is_parent_provider: parent_provider_id == Some(e.key().as_str()),
            })
            .collect()
    }

    /// Get the provider ID to use, preferring healthy ones.
    /// Returns provider_id and model override from config.
    pub async fn resolve_provider(
        &self,
        preferred_id: Option<&str>,
    ) -> Result<(String, Option<String>), ProviderError> {
        let id = self.get_provider_id(preferred_id)?;
        let model = self
            .providers
            .get(&id)
            .map(|entry| entry.provider.resolve_model(None));
        Ok((id, model))
    }
}

impl Default for ProviderRouter {
    fn default() -> Self {
        Self::new(CacheConfig::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Background work waits out a turn on a server that answers one request
    /// at a time, and nowhere else.
    #[tokio::test]
    async fn background_work_waits_for_a_turn_on_a_one_at_a_time_server_only() {
        use std::time::Duration;
        let router = Arc::new(ProviderRouter::default());
        for (id, slots) in [("one", 1), ("four", 4)] {
            router.register_openai(
                id,
                ProviderConfig {
                    parallel_slots: Some(slots),
                    ..Default::default()
                },
            );
        }
        let waits = |id: &'static str| {
            let router = router.clone();
            async move {
                let wait = router.wait_for_turns(id, Duration::from_secs(60));
                tokio::time::timeout(Duration::from_millis(30), wait)
                    .await
                    .is_err()
            }
        };
        assert!(!waits("one").await, "no turn is running");
        let (a, b, _c) = (
            router.begin_turn("one"),
            router.begin_turn("one"),
            router.begin_turn("four"),
        );
        assert!(waits("one").await);
        assert!(!waits("four").await);
        drop(a);
        assert!(waits("one").await, "the other turn still runs");
        drop(b);
        assert!(!waits("one").await);
    }

    /// L2: only a one-slot provider's background calls are told to yield.
    #[test]
    fn an_interactive_request_preempts_background_work_on_a_one_slot_server_only() {
        let router = ProviderRouter::default();
        router.register_openai(
            "one",
            ProviderConfig {
                parallel_slots: Some(1),
                ..Default::default()
            },
        );
        router.register_openai(
            "four",
            ProviderConfig {
                parallel_slots: Some(4),
                ..Default::default()
            },
        );
        let mut one = router.preempt_signal("one");
        let mut four = router.preempt_signal("four");
        router.signal_interactive("one");
        router.signal_interactive("four");
        assert!(one.has_changed().unwrap());
        assert!(!four.has_changed().unwrap());
        one.mark_unchanged();
        four.mark_unchanged();
    }

    #[test]
    fn parallel_slots_reflects_the_registered_providers_own_config() {
        let router = ProviderRouter::default();
        router.register_openai(
            "pinned",
            ProviderConfig {
                parallel_slots: Some(4),
                ..Default::default()
            },
        );
        router.register_openai("unpinned", ProviderConfig::default());

        assert_eq!(router.parallel_slots("pinned"), Some(4));
        assert_eq!(router.parallel_slots("unpinned"), None);
        assert_eq!(router.parallel_slots("does-not-exist"), None);
    }

    #[test]
    fn register_from_row_reads_parallel_slots_out_of_the_config_json_blob() {
        let router = ProviderRouter::default();
        let row = ProviderRow {
            id: "p1".into(),
            name: "llama-server".into(),
            provider_type: "openai_compat".into(),
            base_url: "http://192.168.1.199:8081".into(),
            fallback_priority: 0,
            config: Some(r#"{"model":"qwen3.6","parallel_slots":2}"#.into()),
            status: "disconnected".into(),
            error_message: None,
            created_at: None,
            updated_at: None,
            app_id: None,
        };
        router.register_from_row(&row);
        assert_eq!(router.parallel_slots("p1"), Some(2));
    }

    /// Only an explicit `supports_tools: false` makes a provider tool-less;
    /// every other shape of the blob leaves tools on, for both dialects.
    #[test]
    fn register_from_row_reads_tool_support_out_of_the_config_json_blob() {
        let router = ProviderRouter::default();
        let row = |id: &str, provider_type: &str, config: &str| ProviderRow {
            id: id.into(),
            name: id.into(),
            provider_type: provider_type.into(),
            base_url: "http://box:8080".into(),
            fallback_priority: 0,
            config: Some(config.into()),
            status: "disconnected".into(),
            error_message: None,
            created_at: None,
            updated_at: None,
            app_id: None,
        };
        router.register_from_row(&row(
            "off",
            "openai_compat",
            r#"{"model":"m","supports_tools":false}"#,
        ));
        router.register_from_row(&row(
            "on",
            "openai_compat",
            r#"{"model":"m","supports_tools":true}"#,
        ));
        router.register_from_row(&row("unset", "openai_compat", r#"{"model":"m"}"#));
        router.register_from_row(&row(
            "claude-off",
            "anthropic",
            r#"{"model":"m","supports_tools":false}"#,
        ));
        assert!(!router.supports_tools("off"));
        assert!(router.supports_tools("on"));
        assert!(router.supports_tools("unset"));
        assert!(!router.supports_tools("claude-off"));
    }

    /// The app's limits reach the router from the stored row, for both
    /// dialects; a row without them is not limited, and limits that cannot be
    /// read allow nothing.
    #[test]
    fn register_from_row_reads_the_access_policy_out_of_the_config_json_blob() {
        use bigtiny2_protocol::access::{Level, READ_FILES};
        let router = ProviderRouter::default();
        let level = |provider_type: &str, config: &str| {
            router.register_from_row(&ProviderRow {
                id: "p".into(),
                name: "p".into(),
                provider_type: provider_type.into(),
                base_url: "http://box:8080".into(),
                fallback_priority: 0,
                config: Some(config.into()),
                status: "disconnected".into(),
                error_message: None,
                created_at: None,
                updated_at: None,
                app_id: None,
            });
            router.access("p").and_then(|a| a.level(READ_FILES))
        };
        let ask = r#"{"model":"m","access":{"levels":{"read_files":"ask"}}}"#;
        assert_eq!(level("openai_compat", ask), Some(Level::Ask));
        assert_eq!(level("anthropic", ask), Some(Level::Ask));
        assert_eq!(level("openai_compat", r#"{"model":"m"}"#), None);
        assert_eq!(
            level("openai_compat", r#"{"model":"m","access":{"levels":7}}"#),
            Some(Level::Off)
        );
        // Answers to its questions are saved under the scope the app names,
        // else the row's own id: never for every provider.
        let scope = |config: &str| {
            level("openai_compat", config);
            router.access("p").and_then(|a| a.scope)
        };
        assert_eq!(scope(ask).as_deref(), Some("p"));
        assert_eq!(
            scope(r#"{"model":"m","access":{"scope":"shared"}}"#).as_deref(),
            Some("shared")
        );
    }

    #[test]
    fn self_hosted_provider_with_no_sampling_config_gets_the_repetition_safe_defaults() {
        let router = ProviderRouter::default();
        router.register_openai(
            "llama-server",
            ProviderConfig {
                provider_type: "custom_openai".into(),
                ..Default::default()
            },
        );
        let s = router.sampling("llama-server");
        assert_eq!(s.presence_penalty, Some(1.0));
        assert_eq!(s.top_k, Some(20));
    }

    #[test]
    fn a_configured_sampling_field_overrides_the_default_but_others_still_apply() {
        let router = ProviderRouter::default();
        router.register_openai(
            "llama-server",
            ProviderConfig {
                provider_type: "custom_openai".into(),
                temperature: Some(0.1),
                ..Default::default()
            },
        );
        let s = router.sampling("llama-server");
        assert_eq!(s.temperature, Some(0.1));
        assert_eq!(s.presence_penalty, Some(1.0));
    }

    #[test]
    fn hosted_anthropic_provider_gets_no_sampling_defaults() {
        let router = ProviderRouter::default();
        router.register_anthropic("claude", ProviderConfig::default());
        assert_eq!(router.sampling("claude"), SamplingParams::default());
    }

    #[test]
    fn context_length_reflects_the_registered_providers_own_config() {
        let router = ProviderRouter::default();
        router.register_openai(
            "with-ctx",
            ProviderConfig {
                context_length: Some(32000),
                ..Default::default()
            },
        );
        router.register_openai("no-ctx", ProviderConfig::default());

        assert_eq!(router.context_length("with-ctx"), Some(32000));
        assert_eq!(router.context_length("no-ctx"), None);
        assert_eq!(router.context_length("does-not-exist"), None);
    }

    #[test]
    fn register_from_row_reads_sampling_and_context_length_out_of_the_config_json_blob() {
        let router = ProviderRouter::default();
        let row = ProviderRow {
            id: "p1".into(),
            name: "llama-server".into(),
            provider_type: "custom_openai".into(),
            base_url: "http://192.168.1.199:8081".into(),
            fallback_priority: 0,
            config: Some(
                r#"{"model":"qwen3.6","temperature":0.2,"presence_penalty":1.3,"context_length":32000}"#
                    .into(),
            ),
            status: "disconnected".into(),
            error_message: None,
            created_at: None,
            updated_at: None,
            app_id: None,
        };
        router.register_from_row(&row);
        let s = router.sampling("p1");
        assert_eq!(s.temperature, Some(0.2));
        assert_eq!(s.presence_penalty, Some(1.3));
        assert_eq!(router.context_length("p1"), Some(32000));
    }

    /// Reproduces the real registry that produced a baffling
    /// `401 Missing Authentication header`: a self-hosted box the user had
    /// actually selected was offline (`unhealthy`), while a *keyless*
    /// OpenRouter profile sitting alongside it reported `healthy` — because
    /// `check_health` only GETs `{base_url}/v1/models`, which OpenRouter
    /// serves publicly without auth. The router substituted the keyless
    /// profile and sent it an empty bearer token. An explicit choice must
    /// win even when it is known to be down.
    #[test]
    fn an_explicitly_requested_provider_is_never_swapped_for_a_healthy_one() {
        let router = ProviderRouter::default();
        router.register_openai(
            "qwen-selfhosted",
            ProviderConfig {
                provider_type: "custom_openai".into(),
                base_url: "http://100.82.113.84:8081".into(),
                fallback_priority: 1,
                ..Default::default()
            },
        );
        router.register_openai(
            "openrouter-no-key",
            ProviderConfig {
                provider_type: "openrouter".into(),
                base_url: "https://openrouter.ai/api".into(),
                fallback_priority: 100,
                ..Default::default()
            },
        );
        router.set_health_for_test("qwen-selfhosted", "unhealthy");
        router.set_health_for_test("openrouter-no-key", "healthy");

        assert_eq!(
            router.get_provider_id(Some("qwen-selfhosted")).unwrap(),
            "qwen-selfhosted"
        );
    }

    /// With no explicit preference, `fallback_priority` decides — this is the
    /// contract Kitty's `sync_active_provider` has always assumed when it
    /// promotes the active profile to 1 and demotes the rest to 100. Before
    /// this fix nothing read the field at all and selection followed
    /// arbitrary DashMap order.
    #[test]
    fn unpreferred_selection_follows_fallback_priority_not_map_order() {
        let router = ProviderRouter::default();
        for (id, priority) in [("demoted-a", 100), ("active", 1), ("demoted-b", 100)] {
            router.register_openai(
                id,
                ProviderConfig {
                    provider_type: "custom_openai".into(),
                    fallback_priority: priority,
                    ..Default::default()
                },
            );
            router.set_health_for_test(id, "healthy");
        }
        assert_eq!(router.get_provider_id(None).unwrap(), "active");
    }

    /// Healthy still beats unhealthy when nothing was explicitly requested —
    /// that part of the old behavior was right and is what `fallback.enabled`
    /// retries depend on (`agent::loop_` calls this with `None` on retry).
    #[test]
    fn unpreferred_selection_prefers_healthy_over_a_better_priority_thats_down() {
        let router = ProviderRouter::default();
        router.register_openai(
            "preferred-but-down",
            ProviderConfig {
                fallback_priority: 1,
                ..Default::default()
            },
        );
        router.register_openai(
            "backup-thats-up",
            ProviderConfig {
                fallback_priority: 50,
                ..Default::default()
            },
        );
        router.set_health_for_test("preferred-but-down", "unhealthy");
        router.set_health_for_test("backup-thats-up", "healthy");

        assert_eq!(router.get_provider_id(None).unwrap(), "backup-thats-up");
    }

    /// A `preferred_id` naming a provider that isn't registered at all (a
    /// stale id on an old session, say) still falls back rather than failing.
    /// All-unhealthy registry: unpinned selection must fail rather than run
    /// the turn against a provider the daemon already knows is down — this
    /// was the pre-#6 behavior (`NoHealthyProvider` only fired on an *empty*
    /// map).
    #[test]
    fn unpinned_selection_rejects_an_all_unhealthy_registry() {
        let router = ProviderRouter::default();
        router.register_openai(
            "down-a",
            ProviderConfig {
                fallback_priority: 1,
                ..Default::default()
            },
        );
        router.register_openai(
            "down-b",
            ProviderConfig {
                fallback_priority: 2,
                ..Default::default()
            },
        );
        router.set_health_for_test("down-a", "unhealthy");
        router.set_health_for_test("down-b", "unhealthy");
        assert!(router.get_provider_id(None).is_err());
    }

    /// A provider marked down by the circuit breaker (or a probe) is skipped
    /// on failover re-resolution, even when it outranks the healthy backup by
    /// `fallback_priority` — this is what lets the loop actually fail over
    /// instead of re-picking the same broken endpoint.
    #[test]
    fn an_unhealthy_provider_is_filtered_out_of_unpinned_selection() {
        let router = ProviderRouter::default();
        router.register_openai(
            "circuit-broken",
            ProviderConfig {
                fallback_priority: 1,
                ..Default::default()
            },
        );
        router.register_openai(
            "healthy-backup",
            ProviderConfig {
                fallback_priority: 50,
                ..Default::default()
            },
        );
        router.mark_unhealthy("circuit-broken", "connection reset");

        assert_eq!(router.get_provider_id(None).unwrap(), "healthy-backup");
    }

    /// `disconnected` (never probed — e.g. right after daemon startup) must
    /// stay selectable: with every provider fresh, an unpinned first turn
    /// would otherwise fail before any health probe ran.
    #[test]
    fn disconnected_providers_remain_selectable_unpinned() {
        let router = ProviderRouter::default();
        router.register_openai("fresh", ProviderConfig::default());
        assert_eq!(router.get_provider_id(None).unwrap(), "fresh");
    }

    /// The circuit breaker must not be tripped by non-connectivity errors:
    /// a pinned provider with a bad key stays selectable (the explicit
    /// choice must still win and fail loudly as itself).
    #[test]
    fn a_pinned_provider_is_never_filtered_out() {
        let router = ProviderRouter::default();
        router.register_openai(
            "pinned",
            ProviderConfig {
                fallback_priority: 1,
                ..Default::default()
            },
        );
        router.register_openai(
            "healthy",
            ProviderConfig {
                fallback_priority: 100,
                ..Default::default()
            },
        );
        router.set_health_for_test("pinned", "unhealthy");
        router.set_health_for_test("healthy", "healthy");

        assert_eq!(
            router.get_provider_id(Some("pinned")).unwrap(),
            "pinned",
            "an explicit choice must win even when known to be down"
        );
    }

    #[test]
    fn an_unregistered_preferred_id_falls_back_by_priority() {
        let router = ProviderRouter::default();
        router.register_openai(
            "active",
            ProviderConfig {
                fallback_priority: 1,
                ..Default::default()
            },
        );
        assert_eq!(
            router.get_provider_id(Some("deleted-long-ago")).unwrap(),
            "active"
        );
    }

    // -----------------------------------------------------------------
    // Per-app resolution
    //
    // The V1 behaviour these replace: selection was a daemon-global sort, so
    // "use this one" could only be expressed by demoting every other app's
    // rows. The property that matters most here is that a provider owned by
    // another app is indistinguishable from one that does not exist -- anything
    // softer would route one app's traffic through another's credentials.
    // -----------------------------------------------------------------

    fn owned(router: &ProviderRouter, id: &str, app: Option<&str>, priority: i32) {
        router.register_openai_owned(
            id,
            ProviderConfig {
                fallback_priority: priority,
                ..Default::default()
            },
            app.map(String::from),
        );
    }

    #[test]
    fn an_app_never_resolves_to_another_apps_provider() {
        let router = ProviderRouter::default();
        owned(&router, "theirs", Some("app-b"), 1);

        // Not even as a fallback, and not even when it is the only provider
        // registered: routing here would spend another app's credentials.
        assert!(router
            .resolve_provider_for_app("app-a", None, None)
            .is_err());
        assert!(router
            .resolve_provider_for_app("app-a", Some("theirs"), None)
            .is_err());
        assert!(router
            .resolve_provider_for_app("app-a", None, Some("theirs"))
            .is_err());
    }

    #[test]
    fn the_shared_pool_is_visible_to_everyone() {
        let router = ProviderRouter::default();
        owned(&router, "shared", None, 1);

        for app in ["app-a", "app-b"] {
            assert_eq!(
                router.resolve_provider_for_app(app, None, None).unwrap(),
                "shared"
            );
        }
    }

    #[test]
    fn each_apps_default_wins_for_that_app_only() {
        // Two apps, two defaults, one registry -- and neither disturbs the
        // other. In V1 the second app's activation would have demoted the
        // first's provider to priority 100.
        let router = ProviderRouter::default();
        owned(&router, "for-a", Some("app-a"), 50);
        owned(&router, "for-b", Some("app-b"), 50);
        owned(&router, "shared", None, 1);

        assert_eq!(
            router
                .resolve_provider_for_app("app-a", None, Some("for-a"))
                .unwrap(),
            "for-a"
        );
        assert_eq!(
            router
                .resolve_provider_for_app("app-b", None, Some("for-b"))
                .unwrap(),
            "for-b"
        );
    }

    #[test]
    fn an_explicit_pin_beats_the_app_default() {
        let router = ProviderRouter::default();
        owned(&router, "pinned", Some("app-a"), 100);
        owned(&router, "default", Some("app-a"), 1);

        assert_eq!(
            router
                .resolve_provider_for_app("app-a", Some("pinned"), Some("default"))
                .unwrap(),
            "pinned"
        );
    }

    #[test]
    fn a_pinned_provider_is_used_even_when_unhealthy() {
        // Carried over from V1's `get_provider_id`: a provider the user chose
        // must fail loudly as itself rather than silently substituting another.
        let router = ProviderRouter::default();
        owned(&router, "pinned", Some("app-a"), 100);
        owned(&router, "other", Some("app-a"), 1);
        router.set_health_for_test("pinned", "unhealthy");

        assert_eq!(
            router
                .resolve_provider_for_app("app-a", Some("pinned"), None)
                .unwrap(),
            "pinned"
        );
    }

    #[test]
    fn a_stale_app_default_falls_back_within_the_app() {
        // The default names a provider that has since been deleted.
        let router = ProviderRouter::default();
        owned(&router, "still-here", Some("app-a"), 1);

        assert_eq!(
            router
                .resolve_provider_for_app("app-a", None, Some("deleted-long-ago"))
                .unwrap(),
            "still-here"
        );
    }

    #[test]
    fn an_apps_own_provider_is_preferred_over_shared_by_priority_only() {
        let router = ProviderRouter::default();
        owned(&router, "shared", None, 1);
        owned(&router, "mine", Some("app-a"), 50);

        // With no default set, ordinary priority applies across the visible
        // set -- shared is not special-cased in either direction.
        assert_eq!(
            router
                .resolve_provider_for_app("app-a", None, None)
                .unwrap(),
            "shared"
        );
        // ...and naming it as the app default is how "prefer mine" is said.
        assert_eq!(
            router
                .resolve_provider_for_app("app-a", None, Some("mine"))
                .unwrap(),
            "mine"
        );
    }

    #[test]
    fn unhealthy_providers_are_skipped_but_disconnected_ones_are_not() {
        let router = ProviderRouter::default();
        owned(&router, "down", Some("app-a"), 1);
        owned(&router, "fresh", Some("app-a"), 2);
        router.set_health_for_test("down", "unhealthy");

        // `fresh` is "disconnected" (never probed) -- excluding it too would
        // make the first turn after startup fail before any probe ran.
        assert_eq!(
            router
                .resolve_provider_for_app("app-a", None, None)
                .unwrap(),
            "fresh"
        );
    }

    #[test]
    fn visibility_is_the_same_question_resolution_asks() {
        let router = ProviderRouter::default();
        owned(&router, "mine", Some("app-a"), 1);
        owned(&router, "shared", None, 1);

        assert!(router.is_visible_to("mine", "app-a"));
        assert!(!router.is_visible_to("mine", "app-b"));
        assert!(router.is_visible_to("shared", "app-a"));
        assert!(router.is_visible_to("shared", "app-b"));
        assert!(!router.is_visible_to("never-registered", "app-a"));
    }

    #[test]
    fn an_empty_registry_still_errors() {
        let router = ProviderRouter::default();
        assert!(router.get_provider_id(None).is_err());
        assert!(router.get_provider_id(Some("anything")).is_err());
    }

    /// A self-hosted endpoint is one request at a time unless its operator
    /// says otherwise. Getting this wrong is what produced "Provider sent no
    /// response headers within 30s": a second call queued behind the first on
    /// a single-slot llama-server, received nothing, and timed out — while the
    /// abandoned request kept generating.
    #[test]
    fn self_hosted_dialects_default_to_one_slot_hosted_ones_do_not() {
        for dialect in ["custom_openai", "ollama", "local"] {
            assert_eq!(default_concurrency(dialect, false), 1, "{dialect}");
        }
        for dialect in ["openai", "openrouter", "anthropic"] {
            assert!(default_concurrency(dialect, false) > 1, "{dialect}");
            assert!(default_concurrency(dialect, true) > 1, "{dialect}");
        }
        // A hosted API saved as an OpenAI-compatible custom endpoint is still
        // a hosted API; `local` is always the user's own machine.
        assert_eq!(default_concurrency("custom_openai", true), 8);
        assert_eq!(default_concurrency("ollama", true), 8);
        assert_eq!(default_concurrency("local", true), 1);
    }

    fn row(id: &str, base_url: &str, config: &str) -> ProviderRow {
        ProviderRow {
            id: id.into(),
            name: id.into(),
            provider_type: "openai_compat".into(),
            base_url: base_url.into(),
            fallback_priority: 0,
            config: Some(config.into()),
            status: "disconnected".into(),
            error_message: None,
            created_at: None,
            updated_at: None,
            app_id: None,
        }
    }

    fn concurrency(router: &ProviderRouter, id: &str) -> u32 {
        router.providers.get(id).map(|e| e.concurrency).unwrap()
    }

    /// The reported setup: the default card is DashScope saved as
    /// `custom_openai`, and two more cards sit on one LAN llama-server. The
    /// hosted card gets the hosted default, so a chat and its delegates no
    /// longer run there one at a time; the LAN box keeps one slot. An explicit
    /// `parallel_slots` and an explicit `hosted` from the client both win over
    /// the URL.
    #[test]
    fn a_hosted_custom_endpoint_gets_the_hosted_slot_default() {
        let router = ProviderRouter::default();
        router.register_from_row(&row(
            "dashscope",
            "https://token-plan.ap-southeast-1.maas.aliyuncs.com/compatible-mode",
            r#"{"model":"deepseek-v4.1-flash","provider_dialect":"custom_openai"}"#,
        ));
        router.register_from_row(&row(
            "qwen",
            "http://192.168.1.199:8081",
            r#"{"model":"qwen3.8-27b","provider_dialect":"custom_openai"}"#,
        ));
        router.register_from_row(&row(
            "pinned",
            "https://token-plan.ap-southeast-1.maas.aliyuncs.com/compatible-mode",
            r#"{"provider_dialect":"custom_openai","parallel_slots":2}"#,
        ));
        router.register_from_row(&row(
            "told",
            "https://example.com",
            r#"{"provider_dialect":"custom_openai","hosted":false}"#,
        ));
        assert_eq!(concurrency(&router, "dashscope"), 8);
        assert_eq!(concurrency(&router, "qwen"), 1);
        assert_eq!(concurrency(&router, "pinned"), 2);
        assert_eq!(concurrency(&router, "told"), 1);
        // Still a default, not a measurement — and no `id_slot` pinning for a
        // hosted API that never asked for it.
        assert_eq!(router.parallel_slots("dashscope"), None);
        let c = router.subagent_candidates("", None);
        let dash = c.iter().find(|c| c.provider_id == "dashscope").unwrap();
        assert!(dash.hosted && dash.concurrency_is_guess);
        assert!(!c.iter().find(|c| c.provider_id == "qwen").unwrap().hosted);
    }

    /// `delegate_effort` rides the provider blob; a blank one is no hint.
    #[test]
    fn delegate_effort_is_read_from_the_provider_blob() {
        let router = ProviderRouter::default();
        router.register_from_row(&row(
            "qwen",
            "http://192.168.1.199:8081",
            r#"{"provider_dialect":"custom_openai","delegate_effort":"low"}"#,
        ));
        router.register_from_row(&row(
            "blank",
            "http://192.168.1.199:8081",
            r#"{"provider_dialect":"custom_openai","delegate_effort":" "}"#,
        ));
        assert_eq!(router.delegate_effort("qwen").as_deref(), Some("low"));
        assert_eq!(router.delegate_effort("blank"), None);
        assert_eq!(router.delegate_effort("missing"), None);
    }

    /// `parallel_slots` finally means what its name says. It used to produce
    /// only an advisory `id_slot` hint on the request body — a note to the
    /// server about which slot to use, with nothing actually limiting how many
    /// requests were in flight.
    #[test]
    fn parallel_slots_overrides_the_dialect_default() {
        let router = ProviderRouter::default();
        router.register_openai(
            "many",
            ProviderConfig {
                provider_type: "custom_openai".into(),
                parallel_slots: Some(4),
                ..Default::default()
            },
        );
        router.register_openai(
            "one",
            ProviderConfig {
                provider_type: "custom_openai".into(),
                ..Default::default()
            },
        );
        assert_eq!(
            futures::executor::block_on(router.queue_for("many", 4).limit()),
            4
        );
        assert_eq!(
            futures::executor::block_on(router.queue_for("one", 1).limit()),
            1
        );
    }

    /// The queue must survive `register_from_row`, which re-inserts the whole
    /// `ProviderEntry` on every provider PATCH (activating a profile, changing
    /// a model). A queue living on the entry would be swapped out from under
    /// everything waiting on it — which is why the map is keyed separately.
    #[tokio::test]
    async fn re_registering_a_provider_keeps_the_same_queue() {
        let router = ProviderRouter::default();
        let cfg = || ProviderConfig {
            provider_type: "custom_openai".into(),
            ..Default::default()
        };
        router.register_openai("p", cfg());
        let first = router.queue_for("p", 1);
        let permit = first.acquire("app", Priority::Interactive).await;

        router.register_openai("p", cfg());
        let second = router.queue_for("p", 1);
        assert!(
            Arc::ptr_eq(&first, &second),
            "re-registration must not replace the queue"
        );
        assert_eq!(
            second.in_flight().await,
            1,
            "the in-flight call's slot must still be held"
        );
        drop(permit);
    }

    /// Editing `parallel_slots` takes effect without a daemon restart — and,
    /// unlike V1's swap-the-semaphore approach, without stranding waiters.
    #[tokio::test]
    async fn changing_the_limit_adjusts_the_queue_in_place() {
        let router = ProviderRouter::default();
        let a = router.queue_for("p", 1);
        assert_eq!(a.limit().await, 1);

        a.set_limit(3).await;
        let b = router.queue_for("p", 1);
        assert!(Arc::ptr_eq(&a, &b), "the queue is adjusted, not replaced");
        assert_eq!(b.limit().await, 3);
    }

    /// The permit has to outlive the whole response, not just the request:
    /// releasing it when headers arrive would free the slot while the server
    /// is still generating — exactly the overlap the queue exists to prevent.
    #[tokio::test]
    async fn a_permit_is_held_until_its_stream_is_dropped() {
        let queue = Arc::new(ProviderQueue::new(1));
        let permit = queue.acquire("app", Priority::Interactive).await;
        let inner: Pin<Box<dyn Stream<Item = Delta> + Send>> =
            Box::pin(futures::stream::iter(Vec::<Delta>::new()));
        let stream = PermitStream {
            inner,
            _permit: permit,
        };
        assert_eq!(queue.in_flight().await, 1);

        drop(stream);
        // `QueuePermit::drop` releases on a spawned task, so the slot frees
        // shortly after rather than synchronously.
        for _ in 0..50 {
            if queue.in_flight().await == 0 {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("dropping the stream must release the slot");
    }
}
