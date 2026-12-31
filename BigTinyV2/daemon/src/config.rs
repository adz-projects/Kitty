use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Top-level config: merged from defaults + user overrides.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct BigTinyConfig {
    #[serde(default)]
    pub fallback: FallbackConfig,
    #[serde(default)]
    pub token_management: TokenManagementConfig,
    #[serde(default)]
    pub summarizer: SummarizerConfig,
    #[serde(default)]
    pub memory: MemoryConfig,
    #[serde(default)]
    pub agent: AgentConfig,
    #[serde(default)]
    pub hitl: HITLConfig,
    #[serde(default)]
    pub scheduler: SchedulerConfig,
    #[serde(default)]
    pub logging: LoggingConfig,
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub providers: Vec<ProviderConfig>,
    #[serde(default)]
    pub cache: CacheConfig,
    #[serde(default)]
    pub pathway: PathwayConfig,
    #[serde(default)]
    pub memorabilia: MemorabiliaConfig,
    #[serde(default)]
    pub litert: LiteRtConfig,
    #[serde(default)]
    pub llama: LlamaConfig,
}

/// In-process **LiteRT** engine config — the replacement for the retired
/// llama.cpp engine. Present on every build so a config file
/// round-trips regardless of which engine feature is compiled; `enabled` gates
/// it at runtime. Paths are resolved by the host (Kitty), which knows where it
/// downloaded models and bundled the runtime library.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct LiteRtConfig {
    #[serde(default)]
    pub enabled: bool,
    /// The LiteRT runtime shared library a `.tflite` embedding model runs on
    /// (feature `litert-tflite`): `libLiteRt.dll`, bundled beside the daemon
    /// on Windows. Loaded at runtime via `Library::from_path`.
    #[serde(default)]
    pub lib_path: String,
    /// The embedding model (both platforms). A `.litertlm` bundle
    /// (EmbeddingGemma 2) runs through LiteRT-LM's embedding API and needs
    /// `embed_lib_path`; a `.tflite` (EmbeddingGemma 1) runs through `lib_path`
    /// and needs `tokenizer_path`.
    #[serde(default)]
    pub embed_model_path: String,
    /// Gemma `tokenizer.json`, for a `.tflite` embedding model only.
    #[serde(default)]
    pub tokenizer_path: String,
    /// The LiteRT-LM runtime with the embedding API, for a `.litertlm`
    /// embedding model: `litert-lm-embed.dll` (Windows) or `liblitert-lm.so`
    /// (Android). Separate from the summarizer's `litert-lm.dll`, which is an
    /// older runtime with an incompatible C API (`litert/lm_embedder.rs`).
    #[serde(default)]
    pub embed_lib_path: String,
    /// The older generative summarizer, a `.litertlm` (Windows only), used
    /// until its `.gguf` successor is downloaded ([`LlamaConfig`]).
    #[serde(default)]
    pub summarizer_model_path: String,
}

/// The local summarizer on llama.cpp (`crate::llama`; Windows only). Paths are
/// resolved by the host. Empty `server_path` or `model_path` = not configured.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct LlamaConfig {
    /// `llama-server.exe`, with its libraries beside it.
    #[serde(default)]
    pub server_path: String,
    /// The model (`.gguf`).
    #[serde(default)]
    pub model_path: String,
    /// The model's DFlash2 drafter; empty = run without one.
    #[serde(default)]
    pub draft_path: String,
}

/// Behavioral-memory engine config (`adaptive_pathway`). Empty/minimal keys
/// disable the pathway engine (the default), so the in-process `"pathway"`
/// MCP server is only wired when a host opts in.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PathwayConfig {
    #[serde(default = "default_pathway_enabled")]
    pub enabled: bool,
    /// Filename (relative to `data_dir`) of the fresh `pathway.db`.
    #[serde(default = "default_pathway_db_name")]
    pub db_name: String,
    /// Learn cadence: run the turn-end extract pass every N exchanges.
    #[serde(default = "default_pathway_learn_every_n")]
    pub learn_every_n: u32,
}

impl Default for PathwayConfig {
    fn default() -> Self {
        Self {
            enabled: default_pathway_enabled(),
            db_name: default_pathway_db_name(),
            learn_every_n: default_pathway_learn_every_n(),
        }
    }
}

fn default_pathway_enabled() -> bool {
    false
}
fn default_pathway_db_name() -> String {
    "pathway.db".to_string()
}
fn default_pathway_learn_every_n() -> u32 {
    4
}

/// Declarative factual-memory plugin config (`memorabilia`). Like pathway, it
/// is off by default, so the in-process `"memorabilia"` MCP server and the
/// context-injection hook are only wired when a host opts in.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MemorabiliaConfig {
    #[serde(default = "default_memorabilia_enabled")]
    pub enabled: bool,
    /// Filename (relative to `apps/<app_id>/`) of the memory database.
    #[serde(default = "default_memorabilia_db_name")]
    pub db_name: String,
    /// Learn cadence: run the turn-end ingest pass every N exchanges.
    #[serde(default = "default_memorabilia_learn_every_n")]
    pub learn_every_n: u32,
    /// Background maintenance sweep cadence, seconds (decay/archive, outbox
    /// drain, heavy pass). Mirrors `Config::maintenance_tick_s` on the engine.
    #[serde(default = "default_memorabilia_sweep_interval_s")]
    pub sweep_interval_s: u64,
}

impl Default for MemorabiliaConfig {
    fn default() -> Self {
        Self {
            enabled: default_memorabilia_enabled(),
            db_name: default_memorabilia_db_name(),
            learn_every_n: default_memorabilia_learn_every_n(),
            sweep_interval_s: default_memorabilia_sweep_interval_s(),
        }
    }
}

fn default_memorabilia_enabled() -> bool {
    false
}
fn default_memorabilia_db_name() -> String {
    "memorabilia.db".to_string()
}
fn default_memorabilia_learn_every_n() -> u32 {
    4
}
fn default_memorabilia_sweep_interval_s() -> u64 {
    60
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct ProviderConfig {
    pub name: String,
    pub provider_type: String,
    pub base_url: String,
    pub api_key: String,
    #[serde(default)]
    pub fallback_priority: i32,
    pub model: String,
    /// The `-np`/`--parallel` slot count this provider's own server was
    /// started with, when it's a llama-server-compatible endpoint that
    /// supports pinning a session to a specific KV-cache slot via `id_slot`
    /// (see `prompt_determinism.md`). `None` (the default — most providers,
    /// including Ollama and anything not deliberately configured for this)
    /// means: never send `id_slot` at all. Per-provider rather than a single
    /// daemon-wide setting because different remote llama-server instances
    /// are commonly started with different `--parallel` values, and a
    /// client-side slot count that doesn't match the real server-side one
    /// silently thrashes the KV cache instead of pinning it.
    #[serde(default)]
    pub parallel_slots: Option<u32>,
    /// Whether this provider may host delegate runs: `"preferred"`,
    /// `"allowed"` (the default when absent), or `"never"`.
    ///
    /// The user's own statement, set in Kitty's provider settings. It is step
    /// one of the fallback chain precisely because it is the only signal here
    /// that reflects intent rather than measurement.
    #[serde(default)]
    pub subagent_role: Option<String>,
    /// `"economy" | "moderate" | "premium"`, folded by Kitty from its
    /// OpenRouter catalog (`openrouter::catalog`).
    ///
    /// Pushed down as a scalar rather than the daemon fetching a catalog: the
    /// daemon serves apps other than Kitty and must not acquire a Kitty-shaped
    /// dependency it cannot refresh or validate. `None` for most self-hosted
    /// profiles, which is the ordinary case, not a degenerate one.
    #[serde(default)]
    pub cost_tier: Option<String>,
    /// 0-100 capability score, likewise folded by Kitty from the catalog's
    /// coding/agentic indices.
    #[serde(default)]
    pub capability_rank: Option<i32>,
    /// Sampling overrides for this provider. All `None` by default — serde
    /// silently drops unknown fields on this struct, which is what let these
    /// settings round-trip through Kitty's UI for months without ever
    /// reaching the wire (see `provider::sampling` for the model-aware
    /// defaults applied when a field is left unset on a self-hosted
    /// provider).
    #[serde(default)]
    pub temperature: Option<f64>,
    #[serde(default)]
    pub top_p: Option<f64>,
    /// llama.cpp/Ollama extension; dropped on the wire for hosted
    /// OpenAI-compatible endpoints and unsupported by Anthropic.
    #[serde(default)]
    pub top_k: Option<i32>,
    /// llama.cpp/Ollama extension; dropped on the wire for hosted
    /// OpenAI-compatible endpoints and unsupported by Anthropic.
    #[serde(default)]
    pub min_p: Option<f64>,
    /// Repetition control. llama-server's own default is 0.0 (disabled) —
    /// quantized local models (observed: Qwen3.6 27B via llama-server) can
    /// stream an unbounded repetition loop without this set. See
    /// `provider::sampling::defaults_for`.
    #[serde(default)]
    pub presence_penalty: Option<f64>,
    #[serde(default)]
    pub frequency_penalty: Option<f64>,
    #[serde(default)]
    pub max_tokens: Option<i32>,
    /// Per-provider override for BigTiny's context-window budgeting
    /// (`agent::loop_`'s compaction threshold calc), overriding the
    /// daemon-wide `token_management.max_context_tokens` for sessions on
    /// this provider.
    #[serde(default)]
    pub context_length: Option<i32>,
    /// Per-provider "response timeout" — seconds of *idle* time allowed on an
    /// SSE stream before the daemon treats the provider as stuck and aborts
    /// the turn with a transient error (default 120s). Only gates on bytes
    /// not arriving; a long, actively-streaming turn is never capped.
    /// Mirrored out of the transport `config` JSON blob as `idle_timeout_secs`
    /// (see `ProviderRouter::register_from_row`), and resolved to a
    /// `Duration` by `ProviderConfig::idle_timeout` (invalid/missing → 120s).
    #[serde(default)]
    pub idle_timeout_secs: Option<f64>,
    /// Opt-in for `Provider::supports_assistant_prefill` on an
    /// OpenAI-compatible endpoint (Ollama or otherwise). Unlike Anthropic's
    /// documented native trailing-assistant-message continuation, whether an
    /// OpenAI-compatible server actually continues generation from a
    /// trailing partial assistant message (rather than erroring or just
    /// starting a fresh turn) depends on the specific server/chat-template
    /// combination and is NOT part of the OpenAI chat-completions spec —
    /// default `false` until a user has verified it against their own
    /// deployment. Mirrors this project's existing pattern of an explicit
    /// opt-in for provider behavior we can't verify ourselves (e.g. the
    /// `remote`-tier "I understand" warning). See
    /// `agent::loop_::pathway_recall`'s thought-seeding gate.
    #[serde(default)]
    pub experimental_prefill: bool,
    /// This provider's model cannot call tools. Set from the provider's
    /// `config` blob when a client that knows (from a model catalog, or the
    /// user) sends `supports_tools: false`. The agent loop then sends the
    /// model no tools and says so in the stream (a `model_failover` with
    /// reason `no_tool_support`), instead of sending tools a text-only model
    /// will ignore or reject.
    ///
    /// Stored negated so that `Default` -- and every config built from it --
    /// means "can call tools": a wrong default here would silently take every
    /// tool away.
    #[serde(default)]
    pub tools_unsupported: bool,
    /// How an Anthropic model takes reasoning effort: `"adaptive"` for the
    /// current models (`thinking: {type: "adaptive"}` plus
    /// `output_config.effort`; a `budget_tokens` block is a 400 on Opus 4.7+,
    /// Sonnet 5+ and Fable), `"budget"` (or absent) for the older
    /// `thinking: {type: "enabled", budget_tokens}` shape. Written by a client
    /// that detected it (Kitty reads the Models API); absent keeps the budget
    /// behaviour every client had before, so nothing changes for them.
    #[serde(default)]
    pub anthropic_thinking: Option<String>,
    /// The reasoning level a delegate hosted on this provider runs at — a wire
    /// level this model accepts (`low`, its lowest grade, or `on`), never Off.
    /// Written by a client that knows the model's ladder (Kitty detects it per
    /// card) and applied as the delegate session's `thinking_effort`, which
    /// otherwise left delegates on the model's own default — `xhigh` on a
    /// self-hosted Qwen3.8 template. Absent: no level is sent and the model
    /// keeps its own default — guessing one would 400 on a model that takes no
    /// effort parameter at all.
    #[serde(default)]
    pub delegate_effort: Option<String>,
    /// Whether this endpoint is a hosted service (`true`) or a server the user
    /// runs (`false`). Decides the slot default for a provider with no
    /// `parallel_slots`: one in flight for a self-hosted dialect, eight for a
    /// hosted one. Absent: classified from `base_url` (loopback, RFC 1918,
    /// link-local and Tailscale hosts are self-hosted, everything else is
    /// hosted) — which is what moved a hosted OpenAI-compatible endpoint saved
    /// as `custom_openai` off the one-at-a-time default.
    #[serde(default)]
    pub hosted: Option<bool>,
    /// Send the model its own earlier reasoning back as plain text. Absent:
    /// decided from the service and model (`provider::reasoning_echo`), which
    /// is off for a self-hosted server.
    #[serde(default)]
    pub echo_reasoning: Option<bool>,
    /// The model's list price, for a service that does not report what a call
    /// cost. The app sends it from a catalog; absent for a self-hosted model.
    #[serde(default)]
    pub pricing: Option<Pricing>,
    /// `false` for a model known not to take images, which is then not offered
    /// the tool that reads them. Absent: not known.
    #[serde(default)]
    pub vision: Option<bool>,
    /// What this provider's model may do with the app's tools
    /// (`agent::access`). Absent: not limited.
    #[serde(default)]
    pub access: Option<bigtiny2_protocol::AccessPolicy>,
}

/// A model's list price in dollars per token.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Pricing {
    pub prompt: f64,
    pub completion: f64,
    /// Prompt tokens read from, or written to, the provider's cache. Absent:
    /// charged as ordinary prompt tokens.
    #[serde(default)]
    pub cache_read: Option<f64>,
    #[serde(default)]
    pub cache_write: Option<f64>,
}

impl ProviderConfig {
    /// Resolve the per-provider SSE idle-read timeout (see
    /// `idle_timeout_secs`). A missing, zero, negative, or non-finite value
    /// falls back to the 120s default so a malformed blob can never produce a
    /// zero/instant timeout that kills otherwise-healthy turns. The default
    /// was shortened from 300s (see #10): provider connections now send TCP
    /// keepalives (OS-level dead-socket detection in ~1-2 min) and streams
    /// have a total-duration ceiling, so a tighter per-gap idle bound no
    /// longer risks a healthy turn that is merely slow.
    pub fn idle_timeout(&self) -> Duration {
        match self.idle_timeout_secs {
            Some(s) if s.is_finite() && s > 0.0 => Duration::from_secs_f64(s),
            _ => Duration::from_secs(120),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FallbackConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_retry_delay_ms")]
    pub retry_delay_ms: u64,
    #[serde(default = "default_max_retries")]
    pub max_retries: u32,
}

impl Default for FallbackConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            retry_delay_ms: default_retry_delay_ms(),
            max_retries: default_max_retries(),
        }
    }
}

fn default_retry_delay_ms() -> u64 {
    1000
}

fn default_max_retries() -> u32 {
    2
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TokenManagementConfig {
    #[serde(default = "default_max_context_tokens")]
    pub max_context_tokens: i32,
    #[serde(default = "default_compaction_threshold")]
    pub compaction_threshold: f64,
    #[serde(default = "default_compaction_target_ratio")]
    pub compaction_target_ratio: f64,
    #[serde(default = "default_min_compaction_tokens")]
    pub min_compaction_tokens: i32,
    #[serde(default = "default_max_live_tail_tokens")]
    pub max_live_tail_tokens: i32,
    /// Wrap-up valve: the fraction of the model's context window held in
    /// reserve, and the absolute ceiling on that reserve. The effective
    /// reserve is `min(context_length * ratio, cap)` — see
    /// `agent::tokens::context_reserve_tokens` for why `min` and not `max`.
    ///
    /// When remaining room falls below it, the tool loop withdraws every tool
    /// and asks the model to finish the turn, rather than letting the next
    /// request run into the provider's context limit. There is no separate
    /// `enabled` flag: a `cap` of 0 yields a reserve of 0, which never fires.
    #[serde(default = "default_wrapup_reserve_ratio")]
    pub wrapup_reserve_ratio: f64,
    #[serde(default = "default_wrapup_reserve_cap")]
    pub wrapup_reserve_cap: i32,
    #[serde(default = "default_message_mask_head_lines")]
    pub message_mask_head_lines: i32,
    #[serde(default = "default_message_mask_tail_lines")]
    pub message_mask_tail_lines: i32,
    #[serde(default = "default_tool_mask_head")]
    pub tool_mask_head: i32,
    #[serde(default = "default_tool_mask_tail")]
    pub tool_mask_tail: i32,
}

fn default_max_context_tokens() -> i32 {
    64000
}
fn default_compaction_threshold() -> f64 {
    0.6
}
fn default_compaction_target_ratio() -> f64 {
    0.4
}
fn default_min_compaction_tokens() -> i32 {
    16000
}
fn default_max_live_tail_tokens() -> i32 {
    24000
}
fn default_wrapup_reserve_ratio() -> f64 {
    0.25
}
/// Note the relationship to `mcp::tools::MAX_TOOL_OUTPUT_BYTES` (100 KB,
/// roughly 25-33k tokens): a single tool result can be *larger than this
/// reserve*, and parallel calls multiply that. So the wrap-up valve alone can
/// never be a guarantee — one step can carry the history from inside the
/// reserve to past the window in a single bound, and the valve then fires with
/// a request that is already too big to send. That is what the pre-flight
/// guard in `run_tool_loop` is for; this cap is the "start wrapping up" hint,
/// not the last line of defence. Raising it costs usable working room on every
/// turn, which is why the fix was the guard rather than a bigger number.
fn default_wrapup_reserve_cap() -> i32 {
    15000
}
fn default_message_mask_head_lines() -> i32 {
    10
}
fn default_message_mask_tail_lines() -> i32 {
    10
}
fn default_tool_mask_head() -> i32 {
    400
}
fn default_tool_mask_tail() -> i32 {
    400
}

impl Default for TokenManagementConfig {
    fn default() -> Self {
        Self {
            max_context_tokens: default_max_context_tokens(),
            compaction_threshold: default_compaction_threshold(),
            compaction_target_ratio: default_compaction_target_ratio(),
            min_compaction_tokens: default_min_compaction_tokens(),
            max_live_tail_tokens: default_max_live_tail_tokens(),
            wrapup_reserve_ratio: default_wrapup_reserve_ratio(),
            wrapup_reserve_cap: default_wrapup_reserve_cap(),
            message_mask_head_lines: default_message_mask_head_lines(),
            message_mask_tail_lines: default_message_mask_tail_lines(),
            tool_mask_head: default_tool_mask_head(),
            tool_mask_tail: default_tool_mask_tail(),
        }
    }
}

impl TokenManagementConfig {
    /// Clamp the masking thresholds to `>= 0` at load time. A negative value
    /// in a user-supplied YAML used to become a huge `usize` index at the
    /// `as usize` conversion sites in `agent::compaction` (masking tool
    /// output / fenced code blocks), panicking on an out-of-bounds slice.
    /// Line counts can't meaningfully be negative, so clamping is the correct
    /// normalization rather than rejecting the config.
    pub fn sanitize(&mut self) {
        self.message_mask_head_lines = self.message_mask_head_lines.max(0);
        self.message_mask_tail_lines = self.message_mask_tail_lines.max(0);
        self.tool_mask_head = self.tool_mask_head.max(0);
        self.tool_mask_tail = self.tool_mask_tail.max(0);
        // Same reasoning, higher stakes: a ratio above 1.0 makes the wrap-up
        // reserve larger than the whole context window, so the valve is due on
        // every turn at step 0 and the agent can never call a tool again. A
        // negative one means it never fires at all. Both are silent bricking,
        // so clamp rather than reject. NaN survives neither comparison, so it
        // is mapped explicitly.
        if self.wrapup_reserve_ratio.is_nan() {
            self.wrapup_reserve_ratio = default_wrapup_reserve_ratio();
        }
        self.wrapup_reserve_ratio = self.wrapup_reserve_ratio.clamp(0.0, 1.0);
        self.wrapup_reserve_cap = self.wrapup_reserve_cap.max(0);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SummarizerConfig {
    #[serde(default = "default_summarizer_enabled")]
    pub enabled: bool,
    /// `"session_model"` (default) — on a local-summarizer miss, fall back to
    /// whatever provider the caller resolves (the session's own pinned
    /// provider for compaction; the router's current default for
    /// adaptive-pathway's sessionless learn passes). `"off"` skips straight
    /// to an explicit error. See `agent::summarizer_chain` — there is no
    /// third option and never an Ollama-specific one; the fallback goes
    /// through the same `ProviderRouter` every chat turn uses.
    #[serde(default = "default_summarizer_fallback")]
    pub fallback: String,
    #[serde(default = "default_summarizer_temperature")]
    pub temperature: f64,
    #[serde(default = "default_summarizer_timeout_s")]
    pub timeout_s: f64,
    #[serde(default = "default_reserve_exchanges")]
    pub reserve_exchanges: i32,
    #[serde(default = "default_max_slot_items")]
    pub max_slot_items: i32,
}

fn default_summarizer_enabled() -> bool {
    true
}
fn default_summarizer_fallback() -> String {
    "session_model".into()
}
fn default_summarizer_temperature() -> f64 {
    0.1
}
fn default_summarizer_timeout_s() -> f64 {
    30.0
}
fn default_reserve_exchanges() -> i32 {
    3
}
fn default_max_slot_items() -> i32 {
    20
}

impl Default for SummarizerConfig {
    fn default() -> Self {
        Self {
            enabled: default_summarizer_enabled(),
            fallback: default_summarizer_fallback(),
            temperature: default_summarizer_temperature(),
            timeout_s: default_summarizer_timeout_s(),
            reserve_exchanges: default_reserve_exchanges(),
            max_slot_items: default_max_slot_items(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MemoryConfig {
    /// Master switch for the pre-flight FTS5 recall layer (the "detour").
    /// When `false` (or the daemon hasn't seen a `BIGTINY_MEMORY__*` env
    /// override), no recall query runs and the delivered prompt is
    /// byte-identical to the no-memory baseline — zero delta, so prompt-prefix
    /// caching is fully preserved when recall is off.
    #[serde(default = "default_memory_preflight_enabled")]
    pub preflight_enabled: bool,
    /// BM25 relevance gate for retrieved memory. FTS5 BM25 scores are
    /// *negative*, more negative = more relevant. `None` (the default) means
    /// no gate — every best match is accepted. Set to a value like `-2.0`
    /// (accept matches with score <= -2.0) once the `tracing::debug`'d scores
    /// have been studied empirically; it is never hardcoded.
    #[serde(default)]
    pub bm25_threshold: Option<f64>,
    /// Maximum number of historical exchanges to inject into the tail on a
    /// firing recall (each exchange is one User <-> Assistant pair).
    #[serde(default = "default_memory_preflight_results")]
    pub preflight_results: i32,
    /// Deterministic token budget (via tiktoken) for the `active_artifacts`
    /// memory slot. When the merged artifacts exceed this, the *oldest* keys
    /// are dropped until under budget — the draft's "stale-artifact demotion"
    /// realized in code (full text remains searchable in FTS5). Never asks the
    /// summarizer to write a degraded summary.
    #[serde(default = "default_memory_artifacts_max_tokens")]
    pub artifacts_max_tokens: i32,
}

fn default_memory_preflight_enabled() -> bool {
    true
}

fn default_memory_preflight_results() -> i32 {
    1
}

fn default_memory_artifacts_max_tokens() -> i32 {
    1000
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            preflight_enabled: default_memory_preflight_enabled(),
            bm25_threshold: None,
            preflight_results: default_memory_preflight_results(),
            artifacts_max_tokens: default_memory_artifacts_max_tokens(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AgentConfig {
    #[serde(default = "default_max_concurrent_tool_calls")]
    pub max_concurrent_tool_calls: i32,
    /// Seconds to keep a turn running after its SSE receiver disconnects
    /// before cancelling it, so a client that reconnects promptly (a mobile
    /// network handoff, an app briefly backgrounded) doesn't lose in-flight
    /// work — while a genuinely abandoned turn still stops burning tokens
    /// against a paid provider rather than running unobserved forever. See
    /// `Agent::run_turn`'s disconnect watcher.
    #[serde(default = "default_disconnect_grace_secs")]
    pub disconnect_grace_secs: u64,
    /// Governs what `agent::sandbox::check_containment` does when a tool
    /// call's arguments contain *no* path candidates it recognizes (an
    /// unrecognized key name, or a genuinely non-filesystem tool). Default
    /// `false` preserves the historical fail-open behavior documented on
    /// `check_containment` — appropriate for a single-user desktop, where an
    /// escalation-to-approval on every unrecognized call would be pure
    /// friction. Set `true` when the daemon's data root is itself the
    /// security boundary (an app sandbox, e.g. Android) and false positives
    /// from an incomplete `extract_candidate_paths` key list are the safer
    /// failure mode than a silent bypass.
    #[serde(default)]
    pub sandbox_strict: bool,
    /// How many specialist runs may be in flight across the daemon at once.
    ///
    /// Separate from `max_concurrent_tool_calls` (which bounds one turn's tool
    /// fan-out) and from a provider's own `parallel_slots` (which bounds
    /// requests, not agents): a delegate holds its slot across its whole run,
    /// including the stretches where it is executing tools and sending nothing.
    /// Without a bound of its own, a single turn that decides to delegate ten
    /// times commits to ten full agent runs before anyone can see the bill.
    ///
    /// Default 3 — enough for real fan-out on a desktop, low enough that a
    /// runaway is visible rather than ruinous.
    #[serde(default = "default_max_concurrent_specialists")]
    pub max_concurrent_specialists: i32,
    /// Share of a delegate's remaining context window it may spend on
    /// reasoning, when its definition names no cap of its own.
    ///
    /// Delegates are capped by default and ordinary chat is not, deliberately.
    /// A user watching their own conversation can see a model over-thinking and
    /// stop it; nobody is watching a delegate, it blocks the turn that called
    /// it, and it holds one of a small number of concurrency permits while it
    /// does. Cutting off a user's own hard question is the worse failure.
    ///
    /// A quarter, because reasoning is only one claim on the window: tool
    /// results and the structured report need the rest.
    #[serde(default = "default_specialist_reasoning_fraction")]
    pub specialist_reasoning_fraction: f64,
    /// Models that may never host a delegate, as exact ids or `prefix*`
    /// patterns matched case-insensitively.
    ///
    /// Separate from a provider's `subagent_role` because the thing a user
    /// wants to forbid is usually a *model*: denying an expensive flagship must
    /// not also deny the cheap sibling on the same provider profile.
    ///
    /// Checked at final host resolution, not only while scoring — the last step
    /// before refusing is "run on the parent's own provider", and the parent's
    /// model is exactly the one this list exists to keep delegates off.
    #[serde(default)]
    pub subagent_model_deny: Vec<String>,
    /// How long one delegate may run before it is cancelled.
    ///
    /// Matches `SUMMARIZER_OVERALL_TIMEOUT`, and exists for the same reason:
    /// the turn machinery bounds gaps between bytes, not total duration, so a
    /// slow-but-alive run is otherwise unbounded — and this one blocks the
    /// parent's tool call while holding a concurrency permit.
    #[serde(default = "default_specialist_timeout_secs")]
    pub specialist_timeout_secs: u64,
    /// Interactive turns (`/send`) one app may run at once, across all its
    /// sessions. Past it `/send` answers 429. One session already runs one
    /// turn at a time; this bounds an app that opens many sessions, so it
    /// cannot crowd the shared engine out from under the other apps. `0`
    /// means no limit.
    #[serde(default = "default_max_turns_per_app")]
    pub max_turns_per_app: u32,
    /// Detached jobs one app may run at once. Further jobs wait, still
    /// `queued`, rather than being refused: a batch is meant to be submitted
    /// all at once and worked through. `0` means no limit.
    #[serde(default = "default_max_jobs_per_app")]
    pub max_jobs_per_app: u32,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            max_turns_per_app: default_max_turns_per_app(),
            max_jobs_per_app: default_max_jobs_per_app(),
            max_concurrent_tool_calls: default_max_concurrent_tool_calls(),
            disconnect_grace_secs: default_disconnect_grace_secs(),
            sandbox_strict: false,
            max_concurrent_specialists: default_max_concurrent_specialists(),
            specialist_reasoning_fraction: default_specialist_reasoning_fraction(),
            subagent_model_deny: Vec::new(),
            specialist_timeout_secs: default_specialist_timeout_secs(),
        }
    }
}

fn default_max_concurrent_tool_calls() -> i32 {
    5
}

fn default_max_turns_per_app() -> u32 {
    16
}

fn default_max_jobs_per_app() -> u32 {
    4
}

fn default_max_concurrent_specialists() -> i32 {
    3
}

fn default_specialist_reasoning_fraction() -> f64 {
    0.25
}

fn default_specialist_timeout_secs() -> u64 {
    300
}

fn default_disconnect_grace_secs() -> u64 {
    30
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HITLConfig {
    #[serde(default = "default_hitl_policy")]
    pub default_policy: String,
    #[serde(default)]
    pub always_allow_patterns: Vec<String>,
    #[serde(default = "default_auto_reject_patterns")]
    pub auto_reject_patterns: Vec<String>,
    /// Tools every call of which is put to the user, beyond the built-in
    /// `hitl::manager::ALWAYS_ASK_TOOLS`. Exact tool names.
    #[serde(default)]
    pub always_ask_tools: Vec<String>,
}

fn default_hitl_policy() -> String {
    "always_ask".into()
}

fn default_auto_reject_patterns() -> Vec<String> {
    vec![
        "rm -rf /".into(),
        "chmod 777".into(),
        "dd if=".into(),
        "mkfs".into(),
    ]
}

impl Default for HITLConfig {
    fn default() -> Self {
        Self {
            default_policy: default_hitl_policy(),
            always_allow_patterns: vec![],
            auto_reject_patterns: default_auto_reject_patterns(),
            always_ask_tools: vec![],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SchedulerConfig {
    #[serde(default = "default_scheduler_enabled")]
    pub enabled: bool,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            enabled: default_scheduler_enabled(),
        }
    }
}

fn default_scheduler_enabled() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LoggingConfig {
    #[serde(default = "default_log_level")]
    pub level: String,
    #[serde(default)]
    pub json_format: bool,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: default_log_level(),
            json_format: false,
        }
    }
}

fn default_log_level() -> String {
    "info".into()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ServerConfig {
    #[serde(default = "default_server_host")]
    pub host: String,
    #[serde(default = "default_server_port")]
    pub port: u16,
    #[serde(default)]
    pub reload: bool,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: default_server_host(),
            port: default_server_port(),
            reload: false,
        }
    }
}

fn default_server_host() -> String {
    "127.0.0.1".into()
}

fn default_server_port() -> u16 {
    8080
}

/// Prompt-cache-affecting behavior — see `prompt_determinism.md` at the repo
/// root. Slot pinning itself (`id_slot`) moved to a per-provider setting
/// (`ProviderConfig::parallel_slots`) since different remote llama-server
/// instances are commonly started with different `--parallel` values — a
/// single daemon-wide slot count couldn't be correct for more than one of
/// them at once.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CacheConfig {
    #[serde(default = "default_sort_tools")]
    pub sort_tools: bool,
    /// Mark what Claude should cache. It caches nothing without the marks,
    /// and a cached prompt is read at a tenth of the price or less, so this
    /// is on unless a config file says otherwise.
    #[serde(default = "default_anthropic_cache_control")]
    pub anthropic_cache_control: bool,
}

fn default_sort_tools() -> bool {
    true
}

fn default_anthropic_cache_control() -> bool {
    true
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            sort_tools: default_sort_tools(),
            anthropic_cache_control: default_anthropic_cache_control(),
        }
    }
}

impl BigTinyConfig {
    pub fn load(path: &Path) -> Result<Self, String> {
        let contents = std::fs::read_to_string(path)
            .map_err(|e| format!("Failed to read config {}: {}", path.display(), e))?;

        let mut config: Self = serde_yaml::from_str(&contents)
            .map_err(|e| format!("Failed to parse config {}: {}", path.display(), e))?;

        // Clamp raw user input (see `TokenManagementConfig::sanitize`) so a
        // negative masking threshold can never reach the `as usize` use sites.
        config.token_management.sanitize();

        Ok(config)
    }

    /// Merge non-default values from `other` into `self`.
    pub fn merge_non_default(&mut self, other: &Self) {
        if other.fallback != FallbackConfig::default() {
            self.fallback = other.fallback.clone();
        }
        if other.token_management != TokenManagementConfig::default() {
            self.token_management = other.token_management.clone();
        }
        if other.summarizer != SummarizerConfig::default() {
            self.summarizer = other.summarizer.clone();
        }
        if other.memory != MemoryConfig::default() {
            self.memory = other.memory.clone();
        }
        if other.agent != AgentConfig::default() {
            self.agent = other.agent.clone();
        }
        if other.hitl != HITLConfig::default() {
            self.hitl = other.hitl.clone();
        }
        if other.scheduler != SchedulerConfig::default() {
            self.scheduler = other.scheduler.clone();
        }
        if other.logging != LoggingConfig::default() {
            self.logging = other.logging.clone();
        }
        if other.server != ServerConfig::default() {
            self.server = other.server.clone();
        }
        if !other.providers.is_empty() {
            self.providers = other.providers.clone();
        }
        if other.cache != CacheConfig::default() {
            self.cache = other.cache.clone();
        }
        if other.pathway != PathwayConfig::default() {
            self.pathway = other.pathway.clone();
        }
        if other.memorabilia != MemorabiliaConfig::default() {
            self.memorabilia = other.memorabilia.clone();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn temp_yaml(content: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("bigtiny_cfg_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).ok();
        let path = dir.join(format!("config_{}.yaml", uuid::Uuid::new_v4()));
        let mut f = std::fs::File::create(&path).unwrap();
        writeln!(f, "{}", content).unwrap();
        path
    }

    #[test]
    fn test_default_config() {
        let cfg = BigTinyConfig::default();
        assert_eq!(cfg.logging.level, "info");
        assert_eq!(cfg.agent.max_concurrent_tool_calls, 5);
        assert_eq!(cfg.hitl.default_policy, "always_ask");
        assert_eq!(cfg.token_management.max_context_tokens, 64000);
        assert_eq!(cfg.summarizer.reserve_exchanges, 3);
        assert!(cfg.providers.is_empty());
    }

    #[test]
    fn test_load_yaml() {
        let path = temp_yaml(
            r#"logging:
  level: "debug"
hitl:
  default_policy: "require_confirmation"
server:
  host: "127.0.0.1"
  port: 8080
"#,
        );
        let cfg = BigTinyConfig::load(&path).unwrap();
        assert_eq!(cfg.logging.level, "debug");
        assert_eq!(cfg.hitl.default_policy, "require_confirmation");
        assert_eq!(cfg.server.port, 8080);
    }

    #[test]
    fn test_merge_non_default() {
        let mut base = BigTinyConfig::default();
        base.logging.level = "info".into();

        let other = BigTinyConfig {
            agent: AgentConfig {
                max_concurrent_tool_calls: 10,
                ..Default::default()
            },
            ..Default::default()
        };

        base.merge_non_default(&other);
        assert_eq!(base.logging.level, "info"); // preserved
        assert_eq!(base.agent.max_concurrent_tool_calls, 10); // merged
    }

    #[test]
    fn test_load_providers() {
        let path = temp_yaml(
            r#"providers:
  - name: "openai"
    provider_type: "openai_compat"
    base_url: "https://api.openai.com"
    api_key: "sk-test123"
    fallback_priority: 1
    model: "gpt-4"
  - name: "anthropic"
    provider_type: "anthropic"
    base_url: "https://api.anthropic.com"
    api_key: "sk-ant456"
    fallback_priority: 2
    model: "claude-3-opus"
"#,
        );
        let cfg = BigTinyConfig::load(&path).unwrap();
        assert_eq!(cfg.providers.len(), 2);
        assert_eq!(cfg.providers[0].name, "openai");
        assert_eq!(cfg.providers[1].provider_type, "anthropic");
    }

    /// Regression: negative masking thresholds in the YAML must be clamped to
    /// 0 at load, never flow to the `as usize` slicing sites in compaction.
    #[test]
    fn test_load_clamps_negative_masking_thresholds() {
        let path = temp_yaml(
            "token_management:\n  message_mask_head_lines: -5\n  message_mask_tail_lines: -3\n  tool_mask_head: -1\n  tool_mask_tail: -2\n",
        );
        let cfg = BigTinyConfig::load(&path).unwrap();
        assert_eq!(cfg.token_management.message_mask_head_lines, 0);
        assert_eq!(cfg.token_management.message_mask_tail_lines, 0);
        assert_eq!(cfg.token_management.tool_mask_head, 0);
        assert_eq!(cfg.token_management.tool_mask_tail, 0);
    }

    /// WS2: the per-provider idle-read timeout resolves from `idle_timeout_secs`.
    #[test]
    fn test_idle_timeout_resolution() {
        // A valid seconds value becomes the corresponding Duration.
        let cfg = ProviderConfig {
            idle_timeout_secs: Some(120.0),
            ..Default::default()
        };
        assert_eq!(cfg.idle_timeout(), Duration::from_secs(120));

        // Missing (None) falls back to the 120s default.
        let cfg = ProviderConfig::default();
        assert_eq!(cfg.idle_timeout(), Duration::from_secs(120));

        // Invalid values (zero, negative, non-finite) also fall back to 120s.
        for invalid in [Some(0.0), Some(-5.0), Some(f64::NAN), Some(f64::INFINITY)] {
            let cfg = ProviderConfig {
                idle_timeout_secs: invalid,
                ..Default::default()
            };
            assert_eq!(cfg.idle_timeout(), Duration::from_secs(120));
        }
    }
}
