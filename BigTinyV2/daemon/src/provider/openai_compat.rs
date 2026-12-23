use async_trait::async_trait;
use futures::Stream;
use serde_json::Value;
use std::collections::HashMap;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use super::base::{
    classify_provider_error, classify_transport_error, parse_retry_after, read_bounded_error_body,
    Delta, Effort, HealthStatus, ModelInfo, Provider, SamplingParams,
};
use super::reasoning_echo;
use super::schema::SchemaDirective;
use super::tag_split::TagSplitter;
use crate::config::ProviderConfig;
use crate::error::ProviderError;
use crate::network::{maybe_direct_url, TailscaleClient};

/// OpenRouter's nested `reasoning` object for an effort level. Levels go
/// through verbatim — OpenRouter's own catalog lists `minimal`/`xhigh`/`max`
/// for the models that take them, and the app only sends a level it detected
/// for this model. `On` (a toggle-only model) is `{"enabled": true}`.
fn openrouter_reasoning(e: &Effort, max_tokens: Option<i32>) -> Value {
    if !e.is_on() {
        return serde_json::json!({ "enabled": false });
    }
    match (e.wire_level(), max_tokens) {
        // `max_tokens` *instead of* `effort`, not alongside it. OpenRouter
        // routes to many upstreams and several reject a `reasoning` object
        // carrying both, so when a budget is set it is the more specific of the
        // two and wins outright.
        (_, Some(cap)) if cap > 0 => serde_json::json!({ "max_tokens": cap }),
        (Some(level), _) => serde_json::json!({ "effort": level }),
        (None, _) => serde_json::json!({ "enabled": true }),
    }
}

/// Models on OpenRouter whose service caches only what a request marks.
fn caches_by_marks(model: &str) -> bool {
    let m = model.to_ascii_lowercase();
    m.starts_with("anthropic/") || m.starts_with("~anthropic/") || m.starts_with("qwen/")
}

/// Whether a refusal is about the reasoning sent back.
fn mentions_reasoning(body: &str) -> bool {
    let b = body.to_ascii_lowercase();
    b.contains("reasoning") || b.contains("thinking") || b.contains("signature")
}

/// Write the reasoning-effort control for one OpenAI-compatible dialect into a
/// request body.
///
/// * `openai`, `fireworks`, `deepinfra` — a flat `reasoning_effort` string,
///   verbatim; Off is the explicit `"none"` (sending nothing would leave the
///   model reasoning at its own default). `On` has no flat spelling and sends
///   nothing, i.e. the model's default.
/// * `openrouter` — the nested `reasoning` object (see `openrouter_reasoning`).
/// * `custom_openai` / `ollama` — a self-hosted server exposes reasoning
///   several ways and different builds honor different ones, so populate all
///   and let the server use whichever it understands:
///     - `chat_template_kwargs.enable_thinking` — Qwen3 et al. (a boolean
///       toggle baked into the chat template);
///     - `chat_template_kwargs.reasoning_effort` — the graded level the
///       template reads as a variable (`reasoning_effort|default('xhigh')`),
///       verbatim;
///     - top-level `reasoning_effort` — gpt-oss / recent llama-server builds.
///
///   Off → thinking disabled and no effort field; On → thinking enabled, no
///   effort field.
/// * anything else (`local`) has no equivalent and writes nothing.
fn apply_effort(body: &mut Value, dialect: &str, e: &Effort, reasoning_max_tokens: Option<i32>) {
    match dialect {
        "openai" | "fireworks" | "deepinfra" => {
            if !e.is_on() {
                body["reasoning_effort"] = "none".into();
            } else if let Some(level) = e.wire_level() {
                body["reasoning_effort"] = level.into();
            }
        }
        "openrouter" => {
            body["reasoning"] = openrouter_reasoning(e, reasoning_max_tokens);
        }
        "custom_openai" | "ollama" => {
            if body
                .get("chat_template_kwargs")
                .and_then(|v| v.as_object())
                .is_none()
            {
                body["chat_template_kwargs"] = serde_json::json!({});
            }
            let obj = body["chat_template_kwargs"].as_object_mut().unwrap();
            obj.insert("enable_thinking".into(), e.is_on().into());
            if let Some(level) = e.wire_level() {
                obj.insert("reasoning_effort".into(), level.into());
                body["reasoning_effort"] = level.into();
            }
        }
        _ => {}
    }
}

pub struct OpenAICompatibleProvider {
    pub provider_id: String,
    pub config: ProviderConfig,
    client: reqwest::Client,
    /// Dedicated client for the Tailscale direct-address attempt. It bounds
    /// ONLY the connect phase (`network::DIRECT_CONNECT_TIMEOUT`) so an
    /// unreachable LAN address falls back to the tunnel quickly — crucially
    /// WITHOUT a reqwest request-level timeout, which also covers the
    /// response body: the old `.timeout(DIRECT_CONNECT_TIMEOUT)` on the
    /// request killed every direct SSE stream at 3s, before the fallback
    /// could ever matter. A stalled body on this client is bounded by the
    /// SSE idle-read timeout instead (`idle_timeout`).
    direct_client: reqwest::Client,
    tailscale: Arc<TailscaleClient>,
    /// Cached direct-address reachability, `origin -> (reachable, checked at)`
    /// — see `direct_is_reachable`.
    direct_probe: Arc<dashmap::DashMap<String, (bool, Instant)>>,
    /// Set once the service has refused reasoning sent back to it.
    reasoning_refused: AtomicBool,
    /// Whether the server's own chat template keeps earlier reasoning
    /// (`reasoning_echo::template_keeps`), asked at the first request.
    template_keeps_reasoning: tokio::sync::OnceCell<bool>,
    /// SSE idle-read timeout — if no bytes arrive for this long, the stream
    /// is terminated with a transient error (see `parse_openai_sse`). Per
    /// provider, from the config blob's `idle_timeout_secs`, default 120s.
    idle_timeout: Duration,
}

/// Bounds time-to-response-headers on a chat completion. `connect_timeout`
/// only covers TCP/TLS setup — a provider that accepts the connection but
/// stalls before sending response headers would otherwise hold the turn
/// (and the fallback loop) forever. The SSE *body* is never capped by this;
/// that's the per-chunk `idle_timeout`'s job.
const RESPONSE_HEADERS_TIMEOUT: Duration = Duration::from_secs(30);

/// Bounds time-to-headers for the DIRECT Tailscale attempt only. The direct
/// path is an optimization over the tunnel — a half-open/stale LAN address
/// must not burn the full `RESPONSE_HEADERS_TIMEOUT` before falling back.
/// Like the outer wrapper, this resolves as soon as headers arrive and never
/// caps a slow-but-healthy SSE *body* (that's `idle_timeout`'s job).
const DIRECT_HEADERS_TIMEOUT: Duration = Duration::from_secs(5);

/// TCP keepalive probe interval for provider connections (see #10). A
/// dead-but-open TCP connection (peer gone, NAT entry flushed, Android
/// backgrounding the app) used to be detectable only by the SSE idle-read
/// timeout — up to a full `idle_timeout` of stuck silence. Periodic
/// keepalives let the OS time the dead peer out within a few probes and
/// surface it as an ordinary connection error.
/// How long a direct-address reachability verdict is trusted. Long enough
/// that a normal back-and-forth pays for the probe once, short enough that
/// moving off (or onto) the LAN is noticed within a turn or two.
const DIRECT_PROBE_TTL: Duration = Duration::from_secs(60);

/// How long a "not reachable" verdict is trusted. Away from home the direct
/// address normally does not answer, and each re-check used to cost a turn
/// the full probe timeout; a stale verdict is now refreshed in the
/// background anyway, so this only bounds how often that refresh runs.
const DIRECT_PROBE_NEGATIVE_TTL: Duration = Duration::from_secs(600);

/// The URL under which `chat/completions` and `models` sit.
///
/// A plain base (`http://host:8080`, `https://api.openai.com`) gets the
/// conventional `/v1`. A base whose path already ends in an API version
/// segment (`/v1`, Z.ai's `/api/paas/v4`, `/compatible-mode/v1`) is the root
/// as given: appending `/v1` to it would build a path the service does not
/// serve.
pub(super) fn api_root(base_url: &str) -> String {
    let base = base_url.trim_end_matches('/');
    let last = base.rsplit('/').next().unwrap_or("");
    let has_scheme_only = base
        .split("://")
        .nth(1)
        .is_none_or(|rest| !rest.contains('/'));
    let versioned = !has_scheme_only
        && last.len() > 1
        && last.starts_with('v')
        && last[1..].chars().all(|c| c.is_ascii_digit());
    if versioned {
        base.to_string()
    } else {
        format!("{base}/v1")
    }
}

/// `scheme://host:port` of a URL, for keying the direct-probe cache and
/// building the probe request. Falls back to the whole string if it does not
/// parse, which only makes the cache key coarser.
/// The models endpoint sitting beside `url`'s chat-completions endpoint.
///
/// The probe used to request `{scheme}://{host}:{port}/models`, built from
/// `probe_origin`, which discards the path entirely. But the request URL is
/// `{base_url}/v1/chat/completions`, so the models endpoint that actually
/// exists is `{base_url}/v1/models`. llama.cpp happens to serve `/models` at
/// the root as well and so kept working; Ollama and vLLM serve only the
/// `/v1`-prefixed form, and against those the probe answered 404 every time.
/// A failed probe is indistinguishable from an unreachable host, so the
/// direct LAN address was never chosen and every request went the long way
/// round through the tunnel.
///
/// Derived by swapping the sibling path segment rather than by guessing a
/// prefix, so it stays correct for any `base_url` shape.
pub(super) fn models_probe_url(url: &str) -> String {
    match url.strip_suffix("/chat/completions") {
        Some(prefix) => format!("{prefix}/models"),
        // Not the shape this provider builds; fall back to the conventional
        // location rather than to the root, which is the bug being fixed.
        None => format!("{}/v1/models", probe_origin(url)),
    }
}

pub(super) fn probe_origin(url: &str) -> String {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|u| {
            u.host_str()
                .map(|h| (u.scheme().to_string(), h.to_string(), u.port()))
        })
        .map(|(scheme, host, port)| match port {
            Some(p) => format!("{scheme}://{host}:{p}"),
            None => format!("{scheme}://{host}"),
        })
        .unwrap_or_else(|| url.trim_end_matches('/').to_string())
}

const TCP_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);

/// Total-duration ceiling for one streamed response (see #10). The idle-read
/// timeout only bounds *gaps* between bytes — a provider dribbling data fast
/// enough to stay under the idle gap would otherwise hold a turn (and its
/// memory) open indefinitely. A turn cannot legitimately need an hour of
/// continuous streaming; if it does, `idle_timeout_secs` is the knob.
const MAX_STREAM_DURATION: Duration = Duration::from_secs(3600);

impl OpenAICompatibleProvider {
    pub const DEFAULT_MODEL: &'static str = "gpt-4o";

    pub fn new(provider_id: &str, config: ProviderConfig, tailscale: Arc<TailscaleClient>) -> Self {
        let idle_timeout = config.idle_timeout();
        let client = match reqwest::Client::builder()
            // Bound the TCP/TLS setup phase so a provider that accepts the
            // connection but stalls before sending response headers can't
            // block `chat_completion` forever. This does NOT bound the SSE
            // body (a healthy long stream would trip a whole-request timeout
            // — that's the per-chunk `idle_timeout`'s job instead).
            .connect_timeout(std::time::Duration::from_secs(30))
            .tcp_keepalive(TCP_KEEPALIVE_INTERVAL)
            .build()
        {
            Ok(c) => c,
            // Don't degrade silently (see #12): a builder failure must not
            // quietly hand a provider a default client without its
            // connect-timeout/keepalive settings — log it loudly. The
            // provider still constructs (the default client usually works),
            // so this is an error, not a fatal.
            Err(e) => {
                tracing::error!(
                    provider_id = %provider_id,
                    error = %e,
                    "failed to build the provider HTTP client; falling back to a default client (no connect-timeout/keepalive)"
                );
                reqwest::Client::new()
            }
        };
        let direct_client = match reqwest::Client::builder()
            .connect_timeout(crate::network::DIRECT_CONNECT_TIMEOUT)
            .tcp_keepalive(TCP_KEEPALIVE_INTERVAL)
            .build()
        {
            Ok(c) => c,
            Err(e) => {
                tracing::error!(
                    provider_id = %provider_id,
                    error = %e,
                    "failed to build the Tailscale direct HTTP client; falling back to a default client (no connect-timeout/keepalive)"
                );
                reqwest::Client::new()
            }
        };
        Self {
            provider_id: provider_id.into(),
            client,
            direct_client,
            config,
            tailscale,
            direct_probe: Arc::new(dashmap::DashMap::new()),
            reasoning_refused: AtomicBool::new(false),
            template_keeps_reasoning: tokio::sync::OnceCell::new(),
            idle_timeout,
        }
    }

    /// Merges the contiguous *leading* run of `role: "system"` messages into a
    /// single one at the front of the array, leaving everything else (and its
    /// relative order) untouched.
    ///
    /// Context building layers up to 5 separate system messages at the head
    /// (persona, session override, writable-dir hint, anchored first message,
    /// consolidated memory — see `agent/context/builder.rs`), plus an
    /// occasional *mid-conversation* one from `emergency_trim` / the budget
    /// loop. Many chat templates only special-case `messages[0]` (and
    /// sometimes `[1]`) as a mergeable leading system turn and silently drop
    /// any system-role message beyond that position instead of rendering it —
    /// observed on Qwen's official ChatML/tool-calling template, whose
    /// `num_sys` never exceeds 2. Merging the leading run keeps the front
    /// block at `num_sys == 1` (within that limit) while the non-leading
    /// system messages stay rendered.
    ///
    /// Only the leading run is merged: hoisting *every* system message to the
    /// front (the old behavior) moved per-turn tail hints / mid-conversation
    /// markers out of their in-stream position, which defeats KV-prefix
    /// caching for backends keyed on a stable prompt head. Mirrors what
    /// `AnthropicProvider::chat_completion` does for its single `system`
    /// string field.
    fn merge_system_messages(messages: Vec<Value>) -> Vec<Value> {
        let mut out = Vec::with_capacity(messages.len());
        let mut iter = messages.into_iter();

        let mut system_parts: Vec<String> = Vec::new();
        // Consume the contiguous leading system run only; stop at the first
        // non-system message and keep processing the rest verbatim below.
        loop {
            match iter.next() {
                Some(msg) if msg["role"] == "system" => {
                    if let Some(c) = msg["content"].as_str() {
                        system_parts.push(c.to_string());
                    }
                }
                Some(msg) => {
                    out.push(msg);
                    break;
                }
                None => break,
            }
        }

        if !system_parts.is_empty() {
            out.insert(
                0,
                serde_json::json!({
                    "role": "system",
                    "content": system_parts.join("\n\n"),
                }),
            );
        }
        out.extend(iter);
        out
    }

    /// For chat templates that require the only system message to be first
    /// (llama-server's Qwen3, some Ollama templates), which raise on a
    /// tail/mid-stream system message: merge the leading system run, and fold
    /// every later system message into the user message it belongs to (the
    /// next one; the previous one when none follows), as a section at the top
    /// of that message's content.
    ///
    /// Hoisting them all into the leading block instead (the old behaviour)
    /// put each turn's new memory block ahead of the whole conversation, so a
    /// server reusing only the longest common prefix re-read every message on
    /// every turn that injected one. Folded in place, a block stays where it
    /// was on the turn it was added (the builder re-emits it there), and the
    /// prefix is stable.
    fn hoist_all_system_messages(messages: Vec<Value>) -> Vec<Value> {
        let mut out = Self::merge_system_messages(messages);
        let lead = usize::from(out.first().is_some_and(|m| m["role"] == "system"));
        // Pending system text waiting for the next user message.
        let mut pending: Vec<String> = Vec::new();
        let mut result: Vec<Value> = out.drain(..lead).collect();
        for msg in out {
            if msg["role"] == "system" {
                if let Some(c) = msg["content"].as_str() {
                    pending.push(c.to_string());
                }
                continue;
            }
            if msg["role"] == "user" && !pending.is_empty() {
                result.push(Self::prepend_to_content(msg, &pending.join("\n\n")));
                pending.clear();
            } else {
                result.push(msg);
            }
        }
        if !pending.is_empty() {
            let text = pending.join("\n\n");
            match result.iter().rposition(|m| m["role"] == "user") {
                Some(i) => {
                    let m = result[i].take();
                    result[i] = Self::append_to_content(m, &text);
                }
                None => match result.first_mut() {
                    Some(first) if first["role"] == "system" => {
                        let joined =
                            format!("{}\n\n{text}", first["content"].as_str().unwrap_or(""));
                        first["content"] = Value::String(joined);
                    }
                    _ => result.insert(0, serde_json::json!({"role": "system", "content": text})),
                },
            }
        }
        result
    }

    /// `msg` with `text` as a section before its own content (string or
    /// content-part array).
    fn prepend_to_content(mut msg: Value, text: &str) -> Value {
        match msg.get_mut("content") {
            Some(Value::String(c)) => *c = format!("{text}\n\n{c}"),
            Some(Value::Array(parts)) => {
                parts.insert(0, serde_json::json!({"type": "text", "text": text}));
            }
            _ => msg["content"] = Value::String(text.to_string()),
        }
        msg
    }

    /// `msg` with `text` as a section after its own content.
    fn append_to_content(mut msg: Value, text: &str) -> Value {
        match msg.get_mut("content") {
            Some(Value::String(c)) => *c = format!("{c}\n\n{text}"),
            Some(Value::Array(parts)) => {
                parts.push(serde_json::json!({"type": "text", "text": text}));
            }
            _ => msg["content"] = Value::String(text.to_string()),
        }
        msg
    }

    /// Convert `tool_calls[].function.arguments` in assistant messages to the
    /// JSON string the OpenAI-compatible wire format requires.
    ///
    /// Internally the agent loop carries tool-call arguments as a parsed JSON
    /// `Value` (object) everywhere — the provider stream fragments parse the
    /// arguments text into a `Value` (`parse_openai_sse`'s tool-call flush),
    /// `build_assistant_message` persists it as-is, and history reloaded from
    /// the DB has the same shape. The OpenAI/OpenRouter/Azure chat-completions
    /// schema, however, insists `function.arguments` is a JSON **string** —
    /// sending an object yields:
    ///
    /// `Invalid type for 'input[3].arguments': expected a string, but got an
    /// object instead.` (400, `invalid_type`) — observed via OpenRouter
    /// fanning out to Azure/OpenAI once a session has one tool-calling turn
    /// in its history.
    ///
    /// This runs at send time so every message source is covered (fresh
    /// turn, reloaded history, compaction survivors) regardless of how it
    /// was built; already-string arguments (some backends stream a string
    /// and our parse would have normalized them, but third-party-built
    /// messages can arrive string-shaped) are left untouched. The Anthropic
    /// provider is deliberately unaffected: its `convert_tool_calls` maps
    /// `arguments` to the `input` field, which Anthropic expects as an object.
    fn stringify_tool_call_arguments(messages: Vec<Value>) -> Vec<Value> {
        messages
            .into_iter()
            .map(|mut msg| {
                if msg["role"] != "assistant" {
                    return msg;
                }
                let Some(tool_calls) = msg.get_mut("tool_calls").and_then(|v| v.as_array_mut())
                else {
                    return msg;
                };
                for tc in tool_calls.iter_mut() {
                    let Some(args) = tc
                        .get_mut("function")
                        .and_then(|f| f.as_object_mut())
                        .and_then(|f| f.get_mut("arguments"))
                    else {
                        continue;
                    };
                    if args.is_string() {
                        continue;
                    }
                    *args = Value::String(
                        serde_json::to_string(args).unwrap_or_else(|_| "{}".to_string()),
                    );
                }
                msg
            })
            .collect()
    }

    /// Whether plain reasoning text is sent back to this service. In a chat
    /// (`SamplingParams::own_reasoning`) a server the user runs is asked once
    /// for its chat template.
    async fn echoes_plain_reasoning(&self, model: &str, own_reasoning: bool) -> bool {
        let hosted = self
            .config
            .hosted
            .unwrap_or_else(|| crate::network::is_hosted_endpoint(&self.config.base_url));
        if reasoning_echo::wants_plain(
            &self.config.provider_type,
            model,
            hosted,
            self.config.echo_reasoning,
        ) {
            return true;
        }
        if hosted || !own_reasoning || self.config.echo_reasoning.is_some() {
            return false;
        }
        *self
            .template_keeps_reasoning
            .get_or_init(|| self.ask_template_keeps_reasoning())
            .await
    }

    /// llama.cpp's server, and those that copy it, report the loaded model's
    /// chat template at `/props`, beside `/v1`. Any other answer means no.
    async fn ask_template_keeps_reasoning(&self) -> bool {
        let root = api_root(&self.config.base_url);
        let root = root.rsplit_once('/').map_or(root.as_str(), |(r, _)| r);
        let reply = self
            .client
            .get(format!("{root}/props"))
            .header("Authorization", format!("Bearer {}", self.config.api_key))
            .timeout(Duration::from_secs(3))
            .send()
            .await;
        let Ok(reply) = reply.and_then(reqwest::Response::error_for_status) else {
            return false;
        };
        let props: Value = reply.json().await.unwrap_or_default();
        let keeps = props["chat_template"]
            .as_str()
            .is_some_and(reasoning_echo::template_keeps);
        tracing::info!(provider = %self.provider_id, keeps, "asked the server's chat template");
        keeps
    }

    /// Send, waiting only so long for the response to start (see
    /// RESPONSE_HEADERS_TIMEOUT); the SSE body behind it is never capped.
    async fn send_bounded(
        &self,
        url: &str,
        body: &Value,
    ) -> Result<reqwest::Response, ProviderError> {
        tokio::time::timeout(
            RESPONSE_HEADERS_TIMEOUT,
            self.send_preferring_direct(url, body),
        )
        .await
        .map_err(|_| ProviderError::Timeout {
            user_message: format!(
                "Provider sent no response headers within {}s",
                RESPONSE_HEADERS_TIMEOUT.as_secs()
            ),
            raw_message: "timed out waiting for response headers".into(),
            http_status: 0,
        })?
        .map_err(|e| classify_transport_error(&e, format!("failed to reach provider: {e}")))
    }

    /// Is the direct (LAN) address usable right now?
    ///
    /// A cheap cached GET, not the real request. This used to *be* the real
    /// streaming POST, abandoned after `DIRECT_HEADERS_TIMEOUT` — so a model
    /// that takes longer than five seconds to its first token (every local
    /// reasoning model) had its full prompt submitted twice on every turn:
    /// once to the direct address, where the server kept generating for an
    /// abandoned connection, and again to the tunnel. On a single-slot server
    /// the second request then queued behind the first and died at the header
    /// timeout.
    ///
    /// A probe costs nothing to abandon, and caching it means a steady-state
    /// turn pays nothing at all. `false` on timeout, transport error, or any
    /// non-success status — a stale direct address answering `401`/`500` is
    /// not usable, and the tunnel is the authoritative path.
    async fn direct_is_reachable(&self, direct_url: &str) -> bool {
        let origin = probe_origin(direct_url);
        let cached = self.direct_probe.get(&origin).map(|hit| *hit);
        let probe = {
            let client = self.direct_client.clone();
            let url = models_probe_url(direct_url);
            let key = self.config.api_key.clone();
            let cache = self.direct_probe.clone();
            let origin = origin.clone();
            async move {
                let req = client
                    .get(url)
                    .header("Authorization", format!("Bearer {key}"))
                    .send();
                let ok = matches!(
                    tokio::time::timeout(DIRECT_HEADERS_TIMEOUT, req).await,
                    Ok(Ok(resp)) if resp.status().is_success()
                );
                cache.insert(origin, (ok, Instant::now()));
                ok
            }
        };
        match cached {
            Some((ok, at)) => {
                let ttl = if ok {
                    DIRECT_PROBE_TTL
                } else {
                    DIRECT_PROBE_NEGATIVE_TTL
                };
                if at.elapsed() >= ttl {
                    // Stale: answer from the last verdict now and refresh it
                    // on the side, rather than holding this request for up to
                    // the probe timeout. Stamped first so concurrent requests
                    // do not all start a probe.
                    self.direct_probe.insert(origin, (ok, Instant::now()));
                    tokio::spawn(probe);
                }
                ok
            }
            // Never checked: the first request for this origin waits once.
            None => probe.await,
        }
    }

    /// If `url`'s host is a Tailscale peer with a discoverable direct (LAN)
    /// address, tries that address first (via `try_direct`: connect +
    /// time-to-headers bounded by `DIRECT_HEADERS_TIMEOUT`) and falls back to
    /// the original (tunneled) URL on timeout, transport error, or a
    /// non-success response. A stale direct IP answering `401`/`500` is *not*
    /// a usable response — the tunnel is the authoritative path, so surfacing
    /// a bogus endpoint failure instead of falling back used to kill every
    /// Tailscale-provider turn after a network change. A no-op — single
    /// request, original URL — for every other host (localhost,
    /// non-Tailscale, or no direct address known). Mirrors Python's
    /// `PreferDirectTransport`.
    async fn send_preferring_direct(
        &self,
        url: &str,
        body: &Value,
    ) -> Result<reqwest::Response, reqwest::Error> {
        // Decide the URL first, then send the body exactly once.
        let direct = match maybe_direct_url(&self.tailscale, url).await {
            Some(c) if self.direct_is_reachable(&c).await => Some(c),
            _ => None,
        };
        self.client
            .post(direct.as_deref().unwrap_or(url))
            .header("Authorization", format!("Bearer {}", self.config.api_key))
            .json(body)
            .send()
            .await
    }
}

#[async_trait]
impl Provider for OpenAICompatibleProvider {
    fn provider_id(&self) -> &str {
        &self.provider_id
    }

    fn resolve_model(&self, override_model: Option<&str>) -> String {
        if let Some(m) = override_model {
            return m.into();
        }
        if !self.config.model.is_empty() {
            return self.config.model.clone();
        }
        Self::DEFAULT_MODEL.into()
    }

    /// Unlike Anthropic, whether a trailing partial assistant message
    /// actually continues generation (rather than erroring, or the server
    /// just starting a fresh turn and ignoring it) depends on the specific
    /// OpenAI-compatible server/chat-template combination and isn't part of
    /// the spec -- see `ProviderConfig::experimental_prefill`'s doc comment.
    /// Explicit per-provider opt-in only; never assumed.
    fn supports_assistant_prefill(&self) -> bool {
        self.config.experimental_prefill
    }

    /// Per provider, from its `config` blob -- see `ProviderConfig::supports_tools`.
    fn supports_tools(&self) -> bool {
        !self.config.tools_unsupported
    }

    async fn chat_completion(
        &self,
        messages: Vec<Value>,
        tools: Option<Vec<Value>>,
        sampling: SamplingParams,
        model: Option<String>,
        id_slot: Option<i32>,
        schema: SchemaDirective,
    ) -> Result<Pin<Box<dyn Stream<Item = Delta> + Send>>, ProviderError> {
        let model = self.resolve_model(model.as_deref());
        let url = format!("{}/chat/completions", api_root(&self.config.base_url));
        // Self-hosted chat templates (llama.cpp `llama-server`'s Qwen3, some
        // Ollama templates) raise "System message must be at the beginning of
        // conversation" on any system message that isn't first — but the
        // context builder injects memory/recall as system blocks in the *tail*
        // (kept there for KV-prefix caching on providers that tolerate it, and
        // surfaced after a stop+followup once recall has content). Hoist every
        // system message to a single leading block for these dialects; hosted
        // OpenAI/OpenRouter tolerate mid-stream system messages, so they keep
        // the cache-preserving leading-run-only merge.
        let messages = if matches!(
            self.config.provider_type.as_str(),
            "ollama" | "custom_openai"
        ) {
            Self::hoist_all_system_messages(messages)
        } else {
            Self::merge_system_messages(messages)
        };
        // History can carry tool-call arguments as objects (built this way
        // throughout the daemon) but OpenAI-compatible backends require them
        // as JSON strings — normalize before serializing the body.
        let mut messages = Self::stringify_tool_call_arguments(messages);
        let openrouter = self.config.provider_type == "openrouter";
        let echo = self
            .echoes_plain_reasoning(&model, sampling.own_reasoning)
            .await;
        let echoed = reasoning_echo::apply_openai(
            &mut messages,
            openrouter && self.config.echo_reasoning != Some(false),
            !self.reasoning_refused.load(Ordering::Relaxed),
        );
        // Claude and Qwen behind OpenRouter cache only what is marked: the
        // system prompt (with the tools before it) and the end of the prompt,
        // which the next step and the next turn both extend. The other
        // services there cache by themselves and ignore the marks.
        if openrouter && sampling.session_key.is_some() && caches_by_marks(&model) {
            if let Some(first) = messages.first_mut().filter(|m| m["role"] == "system") {
                reasoning_echo::mark_cache(first);
            }
            reasoning_echo::mark_prompt_end(&mut messages);
        }

        let mut body = serde_json::json!({
            "model": model,
            "messages": null,
            "stream": true,
            "stream_options": {"include_usage": true},
        });
        // Moved in: `json!` would copy it.
        body["messages"] = Value::Array(messages);

        // Keep a chat on the machine that has its prompt cached.
        if let Some(key) = &sampling.session_key {
            if openrouter {
                body["session_id"] = key.clone().into();
            } else if self.config.base_url.contains("//api.openai.com") {
                body["prompt_cache_key"] = key.clone().into();
            }
        }
        if let Some(t) = tools {
            let offered = !t.is_empty();
            body["tools"] = t.into();
            // The tools stay in the prompt so its prefix stays the same;
            // only the call is ruled out (`SamplingParams::no_tool_calls`).
            if offered && sampling.no_tool_calls {
                body["tool_choice"] = "none".into();
            }
        }
        if let Some(t) = sampling.temperature {
            body["temperature"] = t.into();
        }
        if let Some(t) = sampling.top_p {
            body["top_p"] = t.into();
        }
        if let Some(p) = sampling.presence_penalty {
            body["presence_penalty"] = p.into();
        }
        if let Some(f) = sampling.frequency_penalty {
            body["frequency_penalty"] = f.into();
        }
        // Clamp max_tokens to a sane range (mirror of anthropic.rs): a
        // configured 0/negative or absurd value produces an opaque provider
        // 400 on the turn.
        if let Some(m) = sampling.max_tokens {
            if (1..=65536).contains(&m) {
                body["max_tokens"] = m.into();
            }
        }
        // top_k/min_p are llama.cpp/Ollama extensions to the OpenAI-compatible
        // wire format, not part of the spec — a hosted OpenAI-compatible
        // endpoint could reject an unrecognized field. `sampling::defaults_for`
        // only ever fills these for `provider_type` "ollama"/"custom_openai",
        // but a user-typed `temperature`/`top_k` override on a mislabeled
        // profile is still possible, so gate on the wire dialect here too.
        if matches!(
            self.config.provider_type.as_str(),
            "ollama" | "custom_openai"
        ) {
            if let Some(k) = sampling.top_k {
                body["top_k"] = k.into();
            }
            if let Some(p) = sampling.min_p {
                body["min_p"] = p.into();
            }
        }
        // Reasoning effort — dialect-specific; see `apply_effort`.
        if let Some(e) = sampling.effort.as_ref() {
            apply_effort(
                &mut body,
                self.config.provider_type.as_str(),
                e,
                sampling.reasoning_max_tokens,
            );
        } else if let Some(cap) = sampling.reasoning_max_tokens.filter(|&c| c > 0) {
            // Soft per-step reasoning guard when no explicit effort was chosen.
            if self.config.provider_type == "openrouter" {
                body["reasoning"] = serde_json::json!({ "max_tokens": cap });
            }
        }
        // Schema-constrained output. `ResponseFormat` is the hosted-OpenAI
        // shape and goes on verbatim.
        //
        // `Format` is the self-hosted shape, and needs translating here rather
        // than in `provider::schema`: that mapping names the *field* Ollama's
        // and llama.cpp's native APIs read, but this method posts to
        // `/v1/chat/completions`, where a top-level `format` is ignored. So,
        // following the same "populate every spelling and let the server use
        // whichever it understands" approach as `reasoning_effort` above, a
        // schema is written three ways: `format` (a native-API proxy),
        // top-level `json_schema` (llama-server), and a `response_format`
        // *without* `strict` (Ollama's OpenAI-compat layer — llama.cpp ignores
        // the flag and Ollama does not implement OpenAI's strict subset, so
        // asking for it turns a working request into a 400).
        match &schema {
            // Anthropic-only; the router never maps an OpenAI dialect to it.
            SchemaDirective::None | SchemaDirective::OutputFormat(_) => {}
            SchemaDirective::ResponseFormat(v) => {
                body["response_format"] = v.clone();
            }
            SchemaDirective::Format(v) => {
                body["format"] = v.clone();
                if v.is_string() {
                    body["response_format"] = serde_json::json!({"type": "json_object"});
                } else {
                    body["json_schema"] = v.clone();
                    body["response_format"] = serde_json::json!({
                        "type": "json_schema",
                        "json_schema": {"name": "response", "schema": v},
                    });
                }
            }
            // Anthropic-only; `provider::schema::directive_for` never produces
            // one for a dialect this provider serves.
            SchemaDirective::ForcedTool(..) => {
                tracing::warn!(
                    provider_id = %self.provider_id,
                    "ignoring a forced-tool schema directive on an OpenAI-compatible wire"
                );
            }
        }
        if let Some(slot) = id_slot {
            body["id_slot"] = slot.into();
        }

        // Never log the request body itself: it embeds the full conversation
        // (system prompt, history, tool output) at debug level. A shape
        // summary is enough to correlate a request in the logs.
        tracing::debug!(
            provider_id = %self.provider_id,
            model = %model,
            messages = body["messages"].as_array().map(|m| m.len()).unwrap_or(0),
            tools = body["tools"].as_array().map(|t| t.len()).unwrap_or(0),
            "chat_completion request"
        );

        let mut resp = self.send_bounded(&url, &body).await?;
        let mut may_strip = echoed;
        while !resp.status().is_success() {
            let status_code = resp.status().as_u16();
            // `Retry-After` (429/503) must be read before the body is
            // consumed — the retry loop honors it as a backoff floor.
            let retry_after = parse_retry_after(resp.headers());
            // Bounded in both time and size — a stalled error body used to
            // hang the turn forever (see `read_bounded_error_body`).
            let body_text = read_bounded_error_body(resp).await;
            // A service that will not take reasoning back is asked again
            // without it, and not offered it again until the engine restarts.
            // OpenRouter fronts many models, so there it is this request only.
            if may_strip && matches!(status_code, 400 | 422) && mentions_reasoning(&body_text) {
                may_strip = false;
                tracing::warn!(
                    provider_id = %self.provider_id,
                    "the service refused the earlier reasoning sent back; asking again without it"
                );
                if !openrouter {
                    self.reasoning_refused.store(true, Ordering::Relaxed);
                }
                reasoning_echo::strip_openai(&mut body["messages"]);
                resp = self.send_bounded(&url, &body).await?;
                continue;
            }
            return Err(classify_provider_error(
                status_code,
                &body_text,
                retry_after,
            ));
        }

        // Use bytes_stream from the stream feature
        let stream = resp.bytes_stream();
        let mut deltas = parse_openai_sse(stream, self.idle_timeout);
        deltas.keep_plain_reasoning = echo;
        deltas.keep_reasoning_details = openrouter && self.config.echo_reasoning != Some(false);
        Ok(Box::pin(deltas))
    }

    async fn discover_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
        let url = format!("{}/models", api_root(&self.config.base_url));
        let resp = self
            .client
            .get(&url)
            .header("Authorization", format!("Bearer {}", self.config.api_key))
            // Same per-request bound as `check_health` — a stalled provider
            // must not hang model discovery forever.
            .timeout(std::time::Duration::from_secs(5))
            .send()
            .await
            .map_err(|e| classify_transport_error(&e, format!("failed to discover models: {e}")))?;

        if !resp.status().is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(classify_provider_error(0, &body, None));
        }

        let data: Value = resp.json().await.map_err(|e| ProviderError::Other {
            user_message: format!("Failed to parse models response: {}", e),
            raw_message: e.to_string(),
            http_status: 0,
            retry_after_secs: None,
        })?;

        let models: Vec<ModelInfo> = data["data"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|m| {
                        Some(ModelInfo {
                            id: m["id"].as_str()?.to_string(),
                            name: m["name"].as_str().map(|s| s.into()),
                            provider_id: Some(self.provider_id.clone()),
                            context_length: m["max_model_len"]
                                .as_i64()
                                .map(|v| v as i32)
                                .or_else(|| m["context_length"].as_i64().map(|v| v as i32)),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        Ok(models)
    }

    async fn check_health(&self) -> HealthStatus {
        let url = format!("{}/models", api_root(&self.config.base_url));
        let start = std::time::Instant::now();

        // A per-request timeout, not the shared client's default — `self.client`
        // is also used for chat completions, which can legitimately run far
        // longer than a health probe should ever be allowed to block for.
        match self
            .client
            .get(&url)
            .header("Authorization", format!("Bearer {}", self.config.api_key))
            .timeout(std::time::Duration::from_secs(5))
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {
                let latency = start.elapsed().as_secs_f64() * 1000.0;
                HealthStatus {
                    status: "healthy".into(),
                    latency_ms: Some(latency),
                    error: None,
                }
            }
            Ok(resp) => HealthStatus {
                status: "unhealthy".into(),
                latency_ms: Some(start.elapsed().as_secs_f64() * 1000.0),
                error: Some(format!("HTTP {}", resp.status().as_u16())),
            },
            Err(e) => HealthStatus {
                status: "unhealthy".into(),
                latency_ms: None,
                error: Some(e.to_string()),
            },
        }
    }
}

/// Parse OpenAI-compatible SSE stream into Delta chunks.
///
/// Buffers a trailing partial line across polls (`buf`) and queues every Delta
/// produced while parsing one chunk (`pending`) since a single chunk routinely
/// contains multiple `data:` frames — returning after the first one silently
/// dropped the rest. `Poll::Pending` from the inner stream is propagated as-is,
/// never conflated with end-of-stream.
/// Accumulates one streamed tool call across however many `tool_calls[]`
/// delta fragments it arrives in. The server sends `name` once, in the
/// first fragment for a given `index` — everything after that is
/// incremental `arguments` text only.
#[derive(Default)]
struct PendingToolCall {
    id: Option<String>,
    r#type: Option<String>,
    name: Option<String>,
    arguments: String,
}

/// Cap on the line buffer between newlines — a broken/hostile provider
/// streaming garbage with no newlines used to grow `buf` without limit (OOM
/// vector, see #7). Any line past this is terminated as a transient error.
/// Chosen far above any legitimate single JSON SSE frame.
const MAX_SSE_LINE_BYTES: usize = 8 * 1024 * 1024;
/// Cap on accumulated streamed tool-argument text per tool call — the old
/// code grew `PendingToolCall::arguments` unboundedly. Same reasoning as
/// `MAX_SSE_LINE_BYTES`; 1MB is far beyond any realistic tool signature.
const MAX_TOOL_ARGUMENTS_BYTES: usize = 1024 * 1024;

type RawBytesStream = Pin<Box<dyn Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Send>>;

struct OpenAISSEStream {
    /// `tokio_stream::adapters::Timeout` wraps the raw bytes stream: `Item =
    /// Result<Result<Bytes, reqwest::Error>, Elapsed>` — the idle-read
    /// timeout (per-provider `idle_timeout`) resets on every arriving chunk
    /// and fires one `Err(Elapsed)` when nothing has arrived for that long. A
    /// long, actively-streaming turn is never capped.
    inner: Pin<Box<tokio_stream::adapters::Timeout<RawBytesStream>>>,
    tool_call_buf: HashMap<usize, PendingToolCall>,
    /// Raw bytes between newlines, decoded to UTF-8 *only* at complete line
    /// boundaries — decoding per TCP chunk (`String::from_utf8_lossy`) used to
    /// corrupt a multi-byte UTF-8 character split across two chunks.
    buf: Vec<u8>,
    pending: std::collections::VecDeque<Delta>,
    done: bool,
    /// The most recent non-null `finish_reason` seen on any choice. A
    /// `finish_reason` chunk (e.g. `"tool_calls"`) routinely arrives in the
    /// same or a later SSE line than the final tool-call-argument fragment,
    /// while `tool_call_buf` is still non-empty — previously this meant it
    /// only ever got attached to a Delta when the buffer *happened* to
    /// already be empty (essentially never, for a tool-calling turn), and
    /// was otherwise silently dropped instead of surfacing on the `[DONE]`
    /// tool-calls flush.
    last_finish_reason: Option<String>,
    /// Carries `<think>`/`</think>` state across `process_line` calls (i.e.
    /// across SSE chunks), since a single reasoning block routinely spans
    /// many deltas.
    thinking: TagSplitter,
    /// When this stream's response started (see `MAX_STREAM_DURATION`, #10).
    stream_started: Instant,
    /// What this reply's reasoning will be sent back as (`reasoning_echo`).
    reasoning_blocks: Vec<Value>,
    keep_plain_reasoning: bool,
    keep_reasoning_details: bool,
}

fn parse_openai_sse(
    stream: impl Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Send + 'static,
    idle_timeout: Duration,
) -> OpenAISSEStream {
    use tokio_stream::StreamExt as _;
    let inner = Box::pin(stream)
        as Pin<Box<dyn Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Send>>;
    let inner = inner.timeout(idle_timeout);
    OpenAISSEStream {
        inner: Box::pin(inner),
        tool_call_buf: HashMap::new(),
        buf: Vec::new(),
        pending: std::collections::VecDeque::new(),
        done: false,
        last_finish_reason: None,
        thinking: TagSplitter::thinking(),
        stream_started: Instant::now(),
        reasoning_blocks: Vec::new(),
        keep_plain_reasoning: false,
        keep_reasoning_details: false,
    }
}

/// The bucket a streamed tool-call fragment belongs to.
///
/// Accepts a number or a numeric string: the OpenAI spec says `index` is an
/// integer, but real gateways send `"0"`. Anything unrecognizable falls back
/// to `0`, which is right for the overwhelmingly common single-call case.
fn delta_tool_index(v: &Value) -> usize {
    v.as_u64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
        .unwrap_or(0) as usize
}

/// Cap a value before it goes into a log line — a streamed argument blob can
/// be tens of kilobytes, and a diagnostic is not worth flooding the ring
/// buffer Kitty surfaces in Settings.
fn truncate_for_log(s: &str) -> String {
    const MAX: usize = 400;
    if s.len() <= MAX {
        return s.to_string();
    }
    let end = s
        .char_indices()
        .map(|(i, _)| i)
        .take_while(|i| *i <= MAX)
        .last()
        .unwrap_or(0);
    format!("{}… ({} bytes total)", &s[..end], s.len())
}

impl OpenAISSEStream {
    /// Split `<think>...</think>` out of one content fragment. The
    /// cross-fragment bookkeeping lives in `TagSplitter` — a tag spanning
    /// several SSE deltas is the normal case, not the exception.
    fn split_thinking_tags(&mut self, content: &str) -> (String, Option<String>) {
        let split = self.thinking.feed(content);
        let reasoning = if split.inside.is_empty() {
            None
        } else {
            Some(split.inside)
        };
        (split.outside, reasoning)
    }
    /// Flush any accumulated streamed tool calls as a single Delta. Shared by
    /// the `[DONE]` path and the `Poll::Ready(None)` path so a stream that
    /// ends *without* the `[DONE]` marker (some backends just close the
    /// connection) still surfaces its complete tool calls instead of silently
    /// dropping them.
    /// Hand over the gathered reasoning, once, at the end of the reply.
    fn flush_reasoning_blocks(&mut self) {
        if self.reasoning_blocks.is_empty() {
            return;
        }
        self.pending.push_back(Delta {
            reasoning_blocks: Some(std::mem::take(&mut self.reasoning_blocks)),
            role: "assistant".into(),
            content: None,
            reasoning: None,
            tool_calls: None,
            finish_reason: None,
            usage: None,
            error_type: None,
        });
    }

    fn flush_tool_call_buf(&mut self) {
        if self.tool_call_buf.is_empty() {
            return;
        }
        // HashMap iteration order is nondeterministic — sort by the streamed
        // `index` so tool calls execute and transcribe in the order the model
        // emitted them, not in hash order.
        let mut entries: Vec<(usize, PendingToolCall)> = self.tool_call_buf.drain().collect();
        entries.sort_by_key(|(idx, _)| *idx);
        let bad: Vec<String> = entries
            .iter()
            .filter(|(_, buf)| {
                // Empty accumulated arguments are legitimate (a zero-arg tool
                // streams no fragments) — only NON-empty unparseable text is
                // malformed.
                !buf.arguments.is_empty() && serde_json::from_str::<Value>(&buf.arguments).is_err()
            })
            .map(|(_, buf)| buf.name.clone().unwrap_or_else(|| "<unnamed>".into()))
            .collect();
        let tool_calls: Vec<super::base::ToolCall> = entries
            .into_iter()
            .map(|(_, buf)| {
                // `function` must carry BOTH `name` and `arguments` — the
                // agent loop reads `tc.function.get("name")` /
                // `.get("arguments")`. The previous version set
                // `function` to just the parsed arguments object with no
                // `name` key at all (and never captured the streamed
                // `function.name` fragment in the first place), so every
                // tool call executed as an unnamed/"unknown" tool.
                //
                // Malformed (truncated/incomplete) arguments must NOT be
                // silently replaced with `{}` — that executes the tool with
                // empty args (a `read_file` becomes `read_file(path:
                // undefined)`), corrupting user-visible effects. Emit an
                // error delta so the agent loop surfaces a failed call
                // instead. EMPTY accumulated arguments are the opposite
                // case: a zero-argument tool streams no `arguments`
                // fragments at all, so `""` legitimately means `{}` (the
                // Anthropic parser already treats it that way).
                let arguments: Value = if buf.arguments.is_empty() {
                    serde_json::json!({})
                } else {
                    match serde_json::from_str(&buf.arguments) {
                        Ok(v) => v,
                        Err(e) => {
                            tracing::warn!(
                                "tool call {:?} had unparseable streamed arguments: {e}",
                                buf.name
                            );
                            // What did arrive goes along, for a call cut off by the
                            // output limit (`agent::cut_off`); the loop takes it
                            // out before the call is saved.
                            serde_json::json!({
                                "__error": format!("malformed tool arguments: {e}"),
                                crate::agent::cut_off::PARTIAL_KEY: buf.arguments.clone(),
                            })
                        }
                    }
                };
                // A call that finished accumulation with no name is not
                // dispatchable: `execute_tools` would send a tool named `""`
                // to MCP and get back an opaque "unknown tool" failure, with
                // nothing in the logs naming the real problem (its
                // `unwrap_or("unknown")` never fires, because the key exists
                // and is empty). Convert it into the same `__error` sentinel
                // the malformed-arguments path above uses — `execute_one_
                // tool_call` short-circuits on that and hands the model a
                // message it can act on.
                let (name, arguments) = match buf.name {
                    Some(n) if !n.is_empty() => (n, arguments),
                    _ => {
                        tracing::warn!(
                            tool_call_id = ?buf.id,
                            raw_arguments = %truncate_for_log(&buf.arguments),
                            "provider streamed a tool call with no name — dropping it. If this                              recurs on one provider, the arguments above show what it actually sent"
                        );
                        (
                            "unknown".to_string(),
                            serde_json::json!({
                                "__error": "the provider streamed this tool call without a name"
                            }),
                        )
                    }
                };
                let function = serde_json::json!({
                    "name": name,
                    "arguments": arguments,
                });
                super::base::ToolCall {
                    id: buf.id.unwrap_or_default(),
                    r#type: buf.r#type.unwrap_or_else(|| "function".into()),
                    function,
                }
            })
            .collect();
        // Only emit extra error deltas when there was an actual parse failure —
        // the well-formed calls still flow as normal tool_calls below.
        if !bad.is_empty() {
            self.pending.push_back(Delta {
                reasoning_blocks: None,
                role: "assistant".into(),
                content: None,
                reasoning: None,
                tool_calls: None,
                finish_reason: None,
                usage: None,
                error_type: Some(format!(
                    "malformed streamed tool arguments for: {}",
                    bad.join(", ")
                )),
            });
        }
        self.pending.push_back(Delta {
            reasoning_blocks: None,
            role: "assistant".into(),
            content: None,
            reasoning: None,
            tool_calls: Some(tool_calls),
            finish_reason: self.last_finish_reason.take(),
            usage: None,
            error_type: None,
        });
    }

    /// Process one complete SSE line, pushing any resulting Delta(s) onto `pending`.
    /// Returns true if this line signalled stream completion (`[DONE]`).
    fn process_line(&mut self, line: &str) -> bool {
        // Per the SSE spec the colon may be followed by zero-or-more spaces —
        // many llama.cpp-era servers emit `data:{...}` with no space, and a
        // strict `data: ` would silently drop those lines (including a
        // lost `[DONE]`, hanging the turn until the idle timeout).
        let trimmed = line.trim_start();
        let Some(data) = trimmed.strip_prefix("data:").map(|d| d.trim_start()) else {
            return false;
        };

        if data == "[DONE]" {
            self.flush_reasoning_blocks();
            self.flush_tool_call_buf();
            return true;
        }

        let json: Value = match serde_json::from_str(data) {
            Ok(j) => j,
            Err(e) => {
                // Previously dropped silently — a malformed chunk (truncated
                // JSON, non-JSON interleave) then produced no signal at all
                // and the turn ran on until the idle timeout. Log it so the
                // failure is visible in daemon logs.
                tracing::debug!("dropped malformed SSE data line: {e}: {data}");
                return false;
            }
        };

        // A top-level `error` object (many OpenAI-compatible endpoints emit
        // this on mid-stream failures instead of a `choices` chunk) was
        // previously swallowed — the stream then ended with no finish reason
        // at all, feeding the unbounded step-retry path in `agent::loop_`
        // (see #1). Surface it as the same transient-error delta as a dropped
        // connection so `process_stream` routes it through retry/failover.
        if json.get("error").is_some() {
            self.pending.push_back(Delta {
                reasoning_blocks: None,
                role: "assistant".into(),
                content: None,
                reasoning: None,
                tool_calls: None,
                finish_reason: Some("error".into()),
                usage: None,
                error_type: Some("request".into()),
            });
            return true;
        }

        // Standard OpenAI-compatible endpoints send `usage` and the final
        // `choices[].delta.finish_reason` in the SAME chunk. Returning early
        // here used to skip the `choices` parsing below entirely, so the
        // finish reason was never observed, the tool loop never saw a
        // reason to stop, and it kept re-calling the LLM until `max_steps`.
        // Queue the usage Delta but fall through to also process `choices`.
        if let Some(usage) = json.get("usage") {
            let mut usage_map = HashMap::new();
            if let Some(i) = usage["prompt_tokens"].as_i64() {
                usage_map.insert("input_tokens".into(), i as i32);
            }
            if let Some(i) = usage["completion_tokens"].as_i64() {
                usage_map.insert("output_tokens".into(), i as i32);
            }
            // Reasoning/thinking tokens, when the endpoint breaks them out.
            //
            // OpenAI's own spec counts these *inside* `completion_tokens` and
            // reports them here only as a breakdown. Plenty of
            // OpenAI-compatible servers do the opposite and report
            // `completion_tokens` as the visible completion alone — which is
            // why a reasoning model's measured tokens/sec came out a third of
            // what the server itself reported. Recorded as its own field so
            // the consumer can decide (see `agent::loop_`'s
            // `output_tokens_including_reasoning`), rather than guessing here
            // with only half the numbers in hand.
            if let Some(i) = usage["completion_tokens_details"]["reasoning_tokens"].as_i64() {
                usage_map.insert("reasoning_tokens".into(), i as i32);
            }
            // OpenAI-style prompt-cache reporting (also mirrored by some
            // llama.cpp/vLLM-compatible endpoints): tokens served from cache
            // are a *subset* of `prompt_tokens` above, not additional to it —
            // unlike Anthropic, where `input_tokens` already excludes them.
            if let Some(i) = usage["prompt_tokens_details"]["cached_tokens"].as_i64() {
                usage_map.insert("cache_read_tokens".into(), i as i32);
            } else if let Some(i) = json["timings"]["cache_n"].as_i64() {
                // llama-server's own report, sent alongside `usage` in the
                // final chunk: prompt tokens reused from the slot's KV cache.
                // Older builds have no `prompt_tokens_details` at all, so this
                // is the only way to see whether slot pinning is paying off.
                usage_map.insert("cache_read_tokens".into(), i as i32);
            }
            if let Some(ms) = json["timings"]["prompt_ms"].as_f64().filter(|ms| *ms > 0.0) {
                usage_map.insert(crate::provider::base::PREFILL_KEY.into(), ms.round() as i32);
            }
            // OpenRouter reports what it charged. With the user's own upstream
            // key that is only its fee, and the rest is named beside it.
            if let Some(cost) = usage["cost"].as_f64().filter(|c| *c >= 0.0) {
                let upstream = usage["cost_details"]["upstream_inference_cost"]
                    .as_f64()
                    .filter(|c| *c > 0.0 && usage["is_byok"].as_bool() == Some(true))
                    .unwrap_or(0.0);
                // Saturating, like every float-to-int cast.
                let e8 = ((cost + upstream) * 1e8).round() as i32;
                usage_map.insert(crate::provider::base::COST_KEY.into(), e8);
            }
            if !usage_map.is_empty() {
                self.pending.push_back(Delta {
                    reasoning_blocks: None,
                    role: "assistant".into(),
                    content: None,
                    reasoning: None,
                    tool_calls: None,
                    finish_reason: None,
                    usage: Some(usage_map),
                    error_type: None,
                });
            }
        }

        if let Some(choices) = json["choices"].as_array() {
            for choice in choices {
                let delta = &choice["delta"];
                let role = delta["role"].as_str().unwrap_or("assistant").into();
                let mut content = delta["content"].as_str().map(|s| s.to_string());
                let mut reasoning = delta["reasoning_content"]
                    .as_str()
                    .or(delta["reasoning"].as_str())
                    .map(|s| s.to_string());

                match delta["reasoning_details"].as_array() {
                    Some(parts) if self.keep_reasoning_details => {
                        if !parts.is_empty() {
                            // The same text, in the form that keeps its
                            // signature; plain text gathered before the first
                            // of these would be a second copy.
                            self.reasoning_blocks.retain(|b| b.get("field").is_none());
                            reasoning_echo::push_details(&mut self.reasoning_blocks, parts);
                        }
                    }
                    _ if self.keep_plain_reasoning => {
                        for field in ["reasoning_content", "reasoning"] {
                            if let Some(t) = delta[field].as_str().filter(|t| !t.is_empty()) {
                                let details = self
                                    .reasoning_blocks
                                    .last()
                                    .is_some_and(|b| b.get("field").is_none());
                                if !details {
                                    reasoning_echo::push_plain(
                                        &mut self.reasoning_blocks,
                                        field,
                                        t,
                                    );
                                }
                                break;
                            }
                        }
                    }
                    _ => {}
                }

                if let Some(c) = content.take() {
                    let (text, think) = self.split_thinking_tags(&c);
                    content = if text.is_empty() { None } else { Some(text) };
                    if let Some(t) = think {
                        reasoning = Some(reasoning.map(|r| r + &t).unwrap_or(t));
                    }
                }

                if let Some(tc) = delta["tool_calls"].as_array() {
                    for t in tc {
                        // `as_u64` alone treated a stringified index (`"0"`,
                        // which several OpenAI-compatible gateways send) as
                        // absent and folded it into bucket 0 — harmless for a
                        // single call, but it merges *parallel* calls into
                        // one, where their names clobber each other and their
                        // argument fragments concatenate into unparseable
                        // JSON.
                        let index = delta_tool_index(&t["index"]);
                        let entry = self.tool_call_buf.entry(index).or_default();
                        if let Some(i) = t["id"].as_str() {
                            if !i.is_empty() {
                                entry.id = Some(i.into());
                            }
                        }
                        if let Some(tp) = t["type"].as_str() {
                            if !tp.is_empty() {
                                entry.r#type = Some(tp.into());
                            }
                        }
                        // The name arrives once, in the first fragment for
                        // this index. Two guards, and both are load-bearing:
                        //
                        // *Non-empty*, because plenty of gateways (Qwen
                        // Cloud's DeepSeek among them) send
                        // `"function":{"name":"","arguments":"…"}` on every
                        // continuation chunk. `as_str()` returns `Some("")`
                        // for those, so the correctly-captured first-chunk
                        // name was overwritten with a blank on the very next
                        // fragment — the model appeared to call a tool with
                        // no name at all, while its arguments arrived intact.
                        //
                        // *Only when unset*, so a late fragment can never
                        // replace a good name. A differing non-empty name for
                        // the same index means two calls got merged into one
                        // bucket, which is worth saying out loud rather than
                        // silently keeping the last one.
                        if let Some(name) = t["function"]["name"].as_str() {
                            let name = name.trim();
                            if !name.is_empty() {
                                match &entry.name {
                                    None => entry.name = Some(name.to_string()),
                                    Some(existing) if existing != name => {
                                        tracing::warn!(
                                            index,
                                            existing,
                                            incoming = name,
                                            "two different tool names streamed under one index —                                              the provider is reusing or omitting `index`"
                                        );
                                    }
                                    Some(_) => {}
                                }
                            }
                        }
                        if let Some(f) = t["function"]["arguments"].as_str() {
                            if entry.arguments.len() + f.len() > MAX_TOOL_ARGUMENTS_BYTES {
                                // Unbounded per-tool accumulation was an OOM
                                // vector (see #7) — a broken provider
                                // streaming ever-growing argument JSON used to
                                // grow `arguments` forever. Terminate as a
                                // transient error so the turn routes through
                                // retry/failover.
                                self.pending.push_back(Delta {
                                    reasoning_blocks: None,
                                    role: "assistant".into(),
                                    content: None,
                                    reasoning: None,
                                    tool_calls: None,
                                    finish_reason: Some("error".into()),
                                    usage: None,
                                    error_type: Some("request".into()),
                                });
                                return true;
                            }
                            entry.arguments.push_str(f);
                        }
                    }
                }

                let finish_reason: Option<String> =
                    choice["finish_reason"].as_str().map(|s| s.into());
                if let Some(ref fr) = finish_reason {
                    self.last_finish_reason = Some(fr.clone());
                }

                // Nothing meaningful to emit for this choice on its own —
                // a tool-call-argument fragment (if any) has already been
                // folded into `tool_call_buf` above, and `finish_reason` (if
                // present) has just been remembered for whichever Delta
                // ends up completing the turn (either right here, or the
                // `[DONE]` tool-calls flush above).
                if content.is_none() && reasoning.is_none() && finish_reason.is_none() {
                    continue;
                }

                self.pending.push_back(Delta {
                    reasoning_blocks: None,
                    role,
                    content,
                    reasoning,
                    tool_calls: None,
                    finish_reason,
                    usage: None,
                    error_type: None,
                });
            }
        }

        false
    }
}

impl Stream for OpenAISSEStream {
    type Item = Delta;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        loop {
            if let Some(delta) = self.pending.pop_front() {
                return Poll::Ready(Some(delta));
            }
            if self.done {
                return Poll::Ready(None);
            }
            // Total-stream-duration cap (see #10, `MAX_STREAM_DURATION`): the
            // idle-read timeout only bounds gaps between bytes — a provider
            // dribbling data fast enough to beat it must not hold this turn
            // (and its memory) open forever. Buffered content already queued
            // buffered in `pending` are drained first (the check sits below
            // the drain), then the turn gets the usual transient error.
            if self.stream_started.elapsed() >= MAX_STREAM_DURATION {
                self.pending.push_back(Delta {
                    reasoning_blocks: None,
                    role: "assistant".into(),
                    content: None,
                    reasoning: None,
                    tool_calls: None,
                    finish_reason: Some("error".into()),
                    usage: None,
                    error_type: Some("request".into()),
                });
                self.done = true;
                continue;
            }

            match self.inner.as_mut().poll_next(cx) {
                Poll::Ready(Some(Ok(Ok(chunk)))) => {
                    self.buf.extend_from_slice(&chunk);
                    // Unbounded line buffer was an OOM vector (see #7): a
                    // provider streaming garbage without newlines grew `buf`
                    // forever. Any line past the cap is a broken/hostile
                    // stream — terminate with the transient-error delta.
                    if self.buf.len() > MAX_SSE_LINE_BYTES {
                        self.pending.push_back(Delta {
                            reasoning_blocks: None,
                            role: "assistant".into(),
                            content: None,
                            reasoning: None,
                            tool_calls: None,
                            finish_reason: Some("error".into()),
                            usage: None,
                            error_type: Some("request".into()),
                        });
                        self.done = true;
                        continue;
                    }
                    // `memchr` rather than a byte-by-byte `position`. This runs
                    // once per line of every streamed chunk, and the scan
                    // restarts at index 0 each time — on a chunk carrying many
                    // short SSE frames that is the hottest loop in the daemon.
                    while let Some(pos) = memchr::memchr(b'\n', &self.buf) {
                        let mut raw: Vec<u8> = self.buf.drain(..=pos).collect();
                        while matches!(raw.last(), Some(&b'\r') | Some(&b'\n')) {
                            raw.pop();
                        }
                        // Decode only at complete line boundaries — this is
                        // what keeps a multi-byte UTF-8 char split across two
                        // TCP chunks intact (see `buf`'s comment).
                        let line = String::from_utf8(raw)
                            .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
                        if self.process_line(&line) {
                            self.done = true;
                        }
                    }
                    // Loop back: drain anything just queued, or poll inner again if
                    // this chunk had no complete `data:` line yet.
                }
                Poll::Ready(Some(Ok(Err(_)))) => {
                    self.pending.push_back(Delta {
                        reasoning_blocks: None,
                        role: "assistant".into(),
                        content: None,
                        reasoning: None,
                        tool_calls: None,
                        finish_reason: Some("error".into()),
                        usage: None,
                        error_type: Some("request".into()),
                    });
                    self.done = true;
                }
                // The idle-read timeout fired: no bytes arrived within
                // `idle_timeout`. Surface it with the same transient-error
                // shape as an ordinary stream error so `agent::loop_` treats
                // an idle/stuck provider as a transient failure rather than
                // hanging the turn.
                Poll::Ready(Some(Err(_elapsed))) => {
                    self.pending.push_back(Delta {
                        reasoning_blocks: None,
                        role: "assistant".into(),
                        content: None,
                        reasoning: None,
                        tool_calls: None,
                        finish_reason: Some("error".into()),
                        usage: None,
                        error_type: Some("request".into()),
                    });
                    self.done = true;
                }
                Poll::Ready(None) => {
                    // A trailing complete line with no final newline is still
                    // a real SSE line — decode it before finishing.
                    if !self.buf.is_empty() {
                        let raw = std::mem::take(&mut self.buf);
                        let line = String::from_utf8(raw)
                            .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
                        if self.process_line(&line) {
                            self.done = true;
                        }
                    }
                    // Release any held-back partial `<think>` tag as literal
                    // text — the entire reason `TagSplitter::flush` exists.
                    // A stream ending in a dangling `<thi` used to drop those
                    // bytes silently. Inside a think span the tail is
                    // reasoning; outside, ordinary content.
                    let think_tail = self.thinking.flush();
                    if !think_tail.is_empty() {
                        let (content, reasoning) = if self.thinking.is_inside() {
                            (None, Some(think_tail))
                        } else {
                            (Some(think_tail), None)
                        };
                        self.pending.push_back(Delta {
                            reasoning_blocks: None,
                            role: "assistant".into(),
                            content,
                            reasoning,
                            tool_calls: None,
                            finish_reason: None,
                            usage: None,
                            error_type: None,
                        });
                    }
                    self.flush_reasoning_blocks();
                    // Flush any accumulated tool calls: some backends close
                    // the stream without an explicit `[DONE]` marker, and
                    // complete tool-call fragments would otherwise be lost.
                    self.flush_tool_call_buf();
                    if !self.pending.is_empty() {
                        self.done = true;
                        continue;
                    }
                    return Poll::Ready(None);
                }
                Poll::Pending => {
                    return Poll::Pending;
                }
            }
        }
    }
}

#[cfg(test)]
mod effort_tests {
    use super::*;

    fn body_for(dialect: &str, e: Effort) -> Value {
        let mut body = serde_json::json!({});
        apply_effort(&mut body, dialect, &e, None);
        body
    }

    /// Levels above `high` used to be clamped to `high` for the hosted
    /// dialects, collapsing `xhigh`/`max` into one. They now go through as-is.
    #[test]
    fn flat_dialects_send_levels_verbatim_and_off_as_none() {
        for d in ["openai", "fireworks", "deepinfra"] {
            assert_eq!(
                body_for(d, Effort::Custom("xhigh".into()))["reasoning_effort"],
                "xhigh",
                "{d}"
            );
            assert_eq!(body_for(d, Effort::Medium)["reasoning_effort"], "medium");
            // Off is explicit — omission would leave the model reasoning.
            assert_eq!(body_for(d, Effort::Off)["reasoning_effort"], "none");
            assert!(body_for(d, Effort::On).get("reasoning_effort").is_none());
        }
    }

    #[test]
    fn none_parses_as_off() {
        assert_eq!(Effort::from_wire("none"), Some(Effort::Off));
        assert_eq!(Effort::from_wire("Off"), Some(Effort::Off));
        assert_eq!(Effort::from_wire("on"), Some(Effort::On));
        assert_eq!(Effort::from_wire("max"), Some(Effort::Custom("max".into())));
        assert_eq!(Effort::from_wire(""), None);
    }

    /// The self-hosted wire path forwards the level verbatim, so a Qwen3
    /// template's `reasoning_effort` variable gets the real `xhigh`.
    #[test]
    fn self_hosted_sets_template_kwargs() {
        let b = body_for("custom_openai", Effort::Custom("xhigh".into()));
        assert_eq!(b["chat_template_kwargs"]["enable_thinking"], true);
        assert_eq!(b["chat_template_kwargs"]["reasoning_effort"], "xhigh");
        assert_eq!(b["reasoning_effort"], "xhigh");
        let off = body_for("ollama", Effort::Off);
        assert_eq!(off["chat_template_kwargs"]["enable_thinking"], false);
        assert!(off.get("reasoning_effort").is_none());
        let on = body_for("ollama", Effort::On);
        assert_eq!(on["chat_template_kwargs"]["enable_thinking"], true);
        assert!(on.get("reasoning_effort").is_none());
    }

    #[test]
    fn local_writes_nothing() {
        assert_eq!(body_for("local", Effort::High), serde_json::json!({}));
    }

    #[test]
    fn openrouter_uses_a_nested_object_and_can_disable() {
        assert_eq!(
            openrouter_reasoning(&Effort::Off, None),
            serde_json::json!({ "enabled": false })
        );
        assert_eq!(
            openrouter_reasoning(&Effort::High, None),
            serde_json::json!({ "effort": "high" })
        );
        assert_eq!(
            openrouter_reasoning(&Effort::Custom("max".into()), None),
            serde_json::json!({ "effort": "max" })
        );
        assert_eq!(
            openrouter_reasoning(&Effort::On, None),
            serde_json::json!({ "enabled": true })
        );
    }

    /// A budget replaces the effort level rather than accompanying it: several
    /// of the upstreams OpenRouter routes to reject a `reasoning` object
    /// carrying both, and the budget is the more specific of the two.
    #[test]
    fn openrouter_sends_a_reasoning_budget_instead_of_an_effort_level() {
        assert_eq!(
            openrouter_reasoning(&Effort::High, Some(8_000)),
            serde_json::json!({ "max_tokens": 8_000 })
        );
        // "Off" still wins over a budget — a cap is a ceiling on thinking that
        // is happening, not an instruction to start.
        assert_eq!(
            openrouter_reasoning(&Effort::Off, Some(8_000)),
            serde_json::json!({ "enabled": false })
        );
        // A zero budget is not a field worth sending; fall back to the level.
        assert_eq!(
            openrouter_reasoning(&Effort::High, Some(0)),
            serde_json::json!({ "effort": "high" })
        );
    }
}

#[cfg(test)]
mod sse_tests {
    use super::*;
    use futures::{stream, StreamExt};

    #[tokio::test]
    async fn multiple_data_lines_in_one_chunk_are_all_emitted() {
        let chunk = "data: {\"choices\":[{\"delta\":{\"content\":\"Hello\"}}]}\n\n\
                     data: {\"choices\":[{\"delta\":{\"content\":\" world\"}}]}\n\n";
        let inner = stream::iter(vec![Ok::<bytes::Bytes, reqwest::Error>(
            bytes::Bytes::from(chunk),
        )]);
        let deltas: Vec<Delta> = parse_openai_sse(inner, Duration::from_secs(300))
            .collect()
            .await;
        let contents: Vec<String> = deltas.into_iter().filter_map(|d| d.content).collect();
        assert_eq!(contents, vec!["Hello".to_string(), " world".to_string()]);
    }

    #[tokio::test]
    async fn data_line_split_across_chunk_boundary_still_parses() {
        let chunk1 = "data: {\"choices\":[{\"delta\":{\"content\":\"Hel";
        let chunk2 = "lo\"}}]}\n\n";
        let inner = stream::iter(vec![
            Ok::<bytes::Bytes, reqwest::Error>(bytes::Bytes::from(chunk1)),
            Ok::<bytes::Bytes, reqwest::Error>(bytes::Bytes::from(chunk2)),
        ]);
        let deltas: Vec<Delta> = parse_openai_sse(inner, Duration::from_secs(300))
            .collect()
            .await;
        let contents: Vec<String> = deltas.into_iter().filter_map(|d| d.content).collect();
        assert_eq!(contents, vec!["Hello".to_string()]);
    }

    #[tokio::test]
    async fn multi_byte_utf8_split_across_chunks_round_trips() {
        // "café" — the é (U+00E9 = UTF-8 0xC3 0xA9) is split across the two
        // chunks: chunk1 ends with the leading 0xC3 byte, chunk2 begins with
        // 0xA9. The old per-chunk `String::from_utf8_lossy` decoded 0xC3 in
        // isolation → replacement char, corrupting the text wherever a
        // multi-byte char straddled a TCP chunk boundary.
        let mut chunk1 = b"data: {\"choices\":[{\"delta\":{\"content\":\"caf".to_vec();
        chunk1.push(0xC3);
        let chunk2 = b"\xA9\"}}]}\n\ndata: [DONE]\n\n".to_vec();
        let inner = stream::iter(vec![
            Ok::<bytes::Bytes, reqwest::Error>(bytes::Bytes::from(chunk1)),
            Ok::<bytes::Bytes, reqwest::Error>(bytes::Bytes::from(chunk2)),
        ]);
        let deltas: Vec<Delta> = parse_openai_sse(inner, Duration::from_secs(300))
            .collect()
            .await;
        let contents: String = deltas.iter().filter_map(|d| d.content.clone()).collect();
        assert_eq!(contents, "café");
    }

    /// The reported Qwen-Cloud/DeepSeek failure: the name arrives correctly on
    /// the first fragment, then every continuation chunk repeats
    /// `"name":""`. `as_str()` returns `Some("")` for those, so the good name
    /// was overwritten and the model appeared to call a nameless tool while
    /// its arguments arrived intact.
    #[tokio::test]
    async fn an_empty_name_on_continuation_chunks_does_not_clobber_the_real_one() {
        let chunks = [
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"read_file","arguments":""}}]}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"","arguments":"{\"path\":"}}]}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"","arguments":"\"a.txt\"}"}}]}}]}"#,
            "data: [DONE]",
        ];
        let calls = drain_tool_calls(&chunks).await;
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(calls[0].function["name"], "read_file");
        assert_eq!(calls[0].function["arguments"]["path"], "a.txt");
    }

    /// `index` is an integer per the spec, but real gateways send `"0"`.
    /// Treating that as absent folded every parallel call into bucket 0,
    /// where the names clobber each other and the argument fragments
    /// concatenate into unparseable JSON.
    #[tokio::test]
    async fn a_stringified_index_keeps_parallel_calls_separate() {
        let chunks = [
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":"0","id":"a","function":{"name":"read_file","arguments":"{\"path\":\"a\"}"}}]}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":"1","id":"b","function":{"name":"write_file","arguments":"{\"path\":\"b\"}"}}]}}]}"#,
            "data: [DONE]",
        ];
        let calls = drain_tool_calls(&chunks).await;
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert_eq!(calls[0].function["name"], "read_file");
        assert_eq!(calls[1].function["name"], "write_file");
    }

    /// A call cut off by the output limit keeps what arrived, for the loop
    /// to save or explain (`agent::cut_off`).
    #[tokio::test]
    async fn a_cut_off_call_carries_what_arrived() {
        let chunks = [
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"lean_file_write","arguments":"{\"path\":\"a.md\",\"content\":\"one\\ntw"}}]}}]}"#,
            r#"data: {"choices":[{"delta":{},"finish_reason":"length"}]}"#,
            "data: [DONE]",
        ];
        let calls = drain_tool_calls(&chunks).await;
        let args = &calls[0].function["arguments"];
        assert!(args["__error"].as_str().unwrap().contains("EOF"), "{args}");
        assert_eq!(
            args[crate::agent::cut_off::PARTIAL_KEY],
            "{\"path\":\"a.md\",\"content\":\"one\\ntw"
        );
    }

    /// A call that never got a name is not dispatchable — sending a tool named
    /// `""` to MCP yields an opaque "unknown tool" failure with nothing in the
    /// logs naming the real problem. It becomes the same `__error` sentinel
    /// the malformed-arguments path uses, which the agent loop short-circuits
    /// on with a message the model can act on.
    #[tokio::test]
    async fn a_tool_call_that_never_got_a_name_becomes_an_error_not_a_blank_call() {
        let chunks = [
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"arguments":"{\"path\":\"a\"}"}}]}}]}"#,
            "data: [DONE]",
        ];
        let calls = drain_tool_calls(&chunks).await;
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_ne!(
            calls[0].function["name"], "",
            "a nameless call must not reach tool dispatch"
        );
        assert!(
            calls[0].function["arguments"]["__error"].is_string(),
            "expected the __error sentinel, got {:?}",
            calls[0].function
        );
    }

    #[test]
    fn delta_tool_index_accepts_numbers_strings_and_garbage() {
        assert_eq!(delta_tool_index(&serde_json::json!(2)), 2);
        assert_eq!(delta_tool_index(&serde_json::json!("2")), 2);
        assert_eq!(delta_tool_index(&serde_json::json!(" 2 ")), 2);
        // Unrecognizable falls back to 0 — right for the single-call case,
        // which is overwhelmingly the common one.
        assert_eq!(delta_tool_index(&serde_json::json!(null)), 0);
        assert_eq!(delta_tool_index(&serde_json::json!("x")), 0);
    }

    /// Feed SSE `data:` lines through the real parser and collect whatever
    /// tool calls come out.
    async fn drain_tool_calls(lines: &[&str]) -> Vec<super::super::base::ToolCall> {
        let body: String = lines.iter().map(|c| format!("{c}\n\n")).collect();
        let inner = stream::iter(vec![Ok::<bytes::Bytes, reqwest::Error>(
            bytes::Bytes::from(body),
        )]);
        parse_openai_sse(inner, Duration::from_secs(300))
            .collect::<Vec<Delta>>()
            .await
            .into_iter()
            .filter_map(|d| d.tool_calls)
            .flatten()
            .collect()
    }

    #[tokio::test]
    async fn complete_tool_calls_are_flushed_when_the_stream_ends_without_done() {
        // Some backends close the connection without ever sending `[DONE]` —
        // accumulated tool-call fragments used to be silently dropped on that
        // path. Flush must surface the complete tool call.
        let chunk = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"a.txt\\\"}\"}}]}}]}\n\n";
        let inner = stream::iter(vec![Ok::<bytes::Bytes, reqwest::Error>(
            bytes::Bytes::from(chunk),
        )]);
        let deltas: Vec<Delta> = parse_openai_sse(inner, Duration::from_secs(300))
            .collect()
            .await;
        let tool_calls = deltas
            .into_iter()
            .find_map(|d| d.tool_calls)
            .expect("expected a Delta carrying tool_calls");
        assert_eq!(tool_calls.len(), 1);
        assert_eq!(tool_calls[0].id, "call_1");
        assert_eq!(
            tool_calls[0].function.get("name").and_then(|v| v.as_str()),
            Some("read_file")
        );
    }

    #[tokio::test]
    async fn idle_read_timeout_terminates_a_silent_stream_as_a_transient_error() {
        // A stream that never yields bytes: once `idle_timeout` elapses the
        // wrapper fires, and we must surface the same transient-error Delta as
        // the ordinary stream-error path (agent::loop_ treats that as a
        // retryable failure rather than hanging the turn). A long,
        // actively-streaming turn is never capped — only idle gaps are.
        let silent = stream::pending::<Result<bytes::Bytes, reqwest::Error>>();
        let deltas: Vec<Delta> = parse_openai_sse(silent, Duration::from_millis(50))
            .collect()
            .await;
        let last = deltas.last().expect("expected at least the error Delta");
        assert_eq!(last.error_type.as_deref(), Some("request"));
        assert_eq!(last.finish_reason.as_deref(), Some("error"));
    }

    #[tokio::test]
    async fn top_level_error_object_surfaces_as_a_transient_error_delta() {
        // An OpenAI-compatible endpoint can fail mid-stream with a top-level
        // `error` object instead of a `choices` chunk. That used to be
        // silently swallowed — the stream ended with no finish reason and the
        // turn ran on unboundedly. It must surface as the same transient-error
        // delta as a dropped connection so `process_stream` retries/fails over.
        let chunk =
            "data: {\"error\": {\"message\": \"upstream failure\", \"type\": \"server_error\"}}\n\n";
        let inner = stream::iter(vec![Ok::<bytes::Bytes, reqwest::Error>(
            bytes::Bytes::from(chunk),
        )]);
        let deltas: Vec<Delta> = parse_openai_sse(inner, Duration::from_secs(300))
            .collect()
            .await;
        let last = deltas.last().expect("expected the error Delta");
        assert_eq!(last.error_type.as_deref(), Some("request"));
        assert_eq!(last.finish_reason.as_deref(), Some("error"));
    }

    /// #7 regression: a provider streaming garbage with no newlines must not
    /// grow the line buffer without bound — past `MAX_SSE_LINE_BYTES` the
    /// stream terminates with the transient-error delta instead of OOMing.
    #[tokio::test]
    async fn an_overlong_line_without_newline_terminates_as_a_transient_error() {
        let garbage = vec![b'x'; MAX_SSE_LINE_BYTES + 1];
        let inner = stream::iter(vec![Ok::<bytes::Bytes, reqwest::Error>(
            bytes::Bytes::from(garbage),
        )]);
        let deltas: Vec<Delta> = parse_openai_sse(inner, Duration::from_secs(300))
            .collect()
            .await;
        assert_eq!(deltas.len(), 1, "exactly one transient-error delta");
        assert_eq!(deltas[0].error_type.as_deref(), Some("request"));
        assert_eq!(deltas[0].finish_reason.as_deref(), Some("error"));
    }

    /// #7 regression: unbounded per-tool argument accumulation must terminate
    /// as a transient error rather than growing memory forever.
    #[tokio::test]
    async fn overlong_tool_arguments_terminate_as_a_transient_error() {
        let payload = serde_json::json!({
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_1",
                        "type": "function",
                        "function": {
                            "name": "boom",
                            "arguments": "x".repeat(MAX_TOOL_ARGUMENTS_BYTES + 1),
                        },
                    }],
                },
            }],
        });
        let chunk = format!("data: {payload}\n\n");
        let inner = stream::iter(vec![Ok::<bytes::Bytes, reqwest::Error>(
            bytes::Bytes::from(chunk),
        )]);
        let deltas: Vec<Delta> = parse_openai_sse(inner, Duration::from_secs(300))
            .collect()
            .await;
        let last = deltas.last().expect("expected the transient-error Delta");
        assert_eq!(last.error_type.as_deref(), Some("request"));
        assert_eq!(last.finish_reason.as_deref(), Some("error"));
    }

    /// #10 regression: a stream open longer than `MAX_STREAM_DURATION` must
    /// terminate as a transient error instead of waiting on a provider that
    /// keeps just enough bytes flowing to beat the idle-read timeout.
    #[tokio::test]
    async fn a_stream_past_the_total_duration_cap_terminates_as_a_transient_error() {
        let silent = stream::pending::<Result<bytes::Bytes, reqwest::Error>>();
        let mut s = parse_openai_sse(silent, Duration::from_secs(300));
        s.stream_started = Instant::now() - (MAX_STREAM_DURATION + Duration::from_secs(1));
        let deltas: Vec<Delta> = s.collect().await;
        let last = deltas.last().expect("expected the transient-error Delta");
        assert_eq!(last.error_type.as_deref(), Some("request"));
        assert_eq!(last.finish_reason.as_deref(), Some("error"));
    }

    #[tokio::test]
    async fn done_marker_ends_stream() {
        let chunk = "data: {\"choices\":[{\"delta\":{\"content\":\"Hi\"}}]}\n\ndata: [DONE]\n\n";
        let inner = stream::iter(vec![Ok::<bytes::Bytes, reqwest::Error>(
            bytes::Bytes::from(chunk),
        )]);
        let deltas: Vec<Delta> = parse_openai_sse(inner, Duration::from_secs(300))
            .collect()
            .await;
        assert_eq!(deltas.len(), 1);
        assert_eq!(deltas[0].content.as_deref(), Some("Hi"));
    }

    #[tokio::test]
    async fn trailing_complete_line_without_newline_is_still_decoded() {
        // A final `data:` line with no trailing `\n` is still a real SSE
        // line — it must be decoded and surfaced at end-of-stream rather than
        // dropped with the buffer.
        let chunk = "data: {\"choices\":[{\"delta\":{\"content\":\"Hi\"}}]}";
        let inner = stream::iter(vec![Ok::<bytes::Bytes, reqwest::Error>(
            bytes::Bytes::from(chunk),
        )]);
        let deltas: Vec<Delta> = parse_openai_sse(inner, Duration::from_secs(300))
            .collect()
            .await;
        let contents: Vec<String> = deltas.into_iter().filter_map(|d| d.content).collect();
        assert_eq!(contents, vec!["Hi".to_string()]);
    }

    #[tokio::test]
    async fn tool_call_captures_name_and_wraps_arguments() {
        // Realistic OpenAI streaming shape: name arrives once in the first
        // fragment, arguments accumulate across several fragments.
        let chunk = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"read_file\",\"arguments\":\"\"}}]}}]}\n\n\
                     data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"path\\\":\"}}]}}]}\n\n\
                     data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"a.txt\\\"}\"}}]}}]}\n\n\
                     data: [DONE]\n\n";
        let inner = stream::iter(vec![Ok::<bytes::Bytes, reqwest::Error>(
            bytes::Bytes::from(chunk),
        )]);
        let deltas: Vec<Delta> = parse_openai_sse(inner, Duration::from_secs(300))
            .collect()
            .await;
        let tool_calls = deltas
            .into_iter()
            .find_map(|d| d.tool_calls)
            .expect("expected a Delta carrying tool_calls");
        assert_eq!(tool_calls.len(), 1);
        let tc = &tool_calls[0];
        assert_eq!(tc.id, "call_1");
        assert_eq!(
            tc.function.get("name").and_then(|v| v.as_str()),
            Some("read_file")
        );
        assert_eq!(
            tc.function
                .get("arguments")
                .and_then(|v| v.get("path"))
                .and_then(|v| v.as_str()),
            Some("a.txt")
        );
    }

    /// Regression: a zero-argument tool streams NO `arguments` fragments at
    /// all, leaving the accumulated string empty. `""` used to hit the JSON
    /// parse error path and surface as the `__error` sentinel — but empty
    /// arguments legitimately mean `{}` (the Anthropic parser already treats
    /// them that way).
    #[tokio::test]
    async fn zero_argument_tool_call_flushes_as_empty_object_not_error() {
        let chunk = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"list_files\"}}]}}]}\n\n\
                     data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n\
                     data: [DONE]\n\n";
        let inner = stream::iter(vec![Ok::<bytes::Bytes, reqwest::Error>(
            bytes::Bytes::from(chunk),
        )]);
        let deltas: Vec<Delta> = parse_openai_sse(inner, Duration::from_secs(300))
            .collect()
            .await;
        assert!(
            deltas.iter().all(|d| d.error_type.is_none()),
            "no error delta for a legitimate zero-arg call: {deltas:?}"
        );
        let tool_calls = deltas
            .into_iter()
            .find_map(|d| d.tool_calls)
            .expect("expected a Delta carrying tool_calls");
        assert_eq!(tool_calls.len(), 1);
        assert_eq!(
            tool_calls[0].function.get("arguments"),
            Some(&serde_json::json!({})),
            "empty streamed arguments must become an empty object"
        );
    }

    /// Regression: `tool_call_buf` is a HashMap, and draining it emitted
    /// tool calls in nondeterministic hash order — scrambling the
    /// transcript/execution sequence. They must come out sorted by the
    /// streamed `index`, regardless of fragment arrival order.
    #[tokio::test]
    async fn tool_calls_flush_sorted_by_index_not_arrival_order() {
        // Fragments for index 2 arrive before index 0; the flush must still
        // order the calls 0, 1, 2.
        let chunk = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":2,\"id\":\"call_c\",\"type\":\"function\",\"function\":{\"name\":\"third\",\"arguments\":\"{}\"}}]}}]}\n\n\
                     data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_a\",\"type\":\"function\",\"function\":{\"name\":\"first\",\"arguments\":\"{}\"}}]}}]}\n\n\
                     data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"call_b\",\"type\":\"function\",\"function\":{\"name\":\"second\",\"arguments\":\"{}\"}}]}}]}\n\n\
                     data: [DONE]\n\n";
        let inner = stream::iter(vec![Ok::<bytes::Bytes, reqwest::Error>(
            bytes::Bytes::from(chunk),
        )]);
        let deltas: Vec<Delta> = parse_openai_sse(inner, Duration::from_secs(300))
            .collect()
            .await;
        let tool_calls = deltas
            .into_iter()
            .find_map(|d| d.tool_calls)
            .expect("expected a Delta carrying tool_calls");
        let names: Vec<&str> = tool_calls
            .iter()
            .filter_map(|tc| tc.function.get("name").and_then(|v| v.as_str()))
            .collect();
        assert_eq!(names, vec!["first", "second", "third"]);
    }

    /// Regression: `OpenAISSEStream` never called `TagSplitter::flush` at
    /// end-of-stream, so a stream ending in a dangling partial tag (`<th`)
    /// dropped those bytes silently. The tail must surface as a final
    /// content delta.
    #[tokio::test]
    async fn dangling_partial_think_tag_is_flushed_at_end_of_stream() {
        let chunk = "data: {\"choices\":[{\"delta\":{\"content\":\"tail<th\"}}]}\n\n";
        let inner = stream::iter(vec![Ok::<bytes::Bytes, reqwest::Error>(
            bytes::Bytes::from(chunk),
        )]);
        let deltas: Vec<Delta> = parse_openai_sse(inner, Duration::from_secs(300))
            .collect()
            .await;
        let content: String = deltas.iter().filter_map(|d| d.content.clone()).collect();
        assert_eq!(
            content, "tail<th",
            "the held-back partial tag must be flushed"
        );
    }

    #[tokio::test]
    async fn think_tag_split_across_sse_chunks_is_still_recognized() {
        // Realistic streaming shape: the model emits `<think>` in one
        // fragment, reasoning content and the closing `</think>` arrive in
        // later fragments. Each `data:` line here is its own SSE event/Delta,
        // exercising `in_thinking` state that must survive across them.
        let chunk = "data: {\"choices\":[{\"delta\":{\"content\":\"<think>\"}}]}\n\n\
                     data: {\"choices\":[{\"delta\":{\"content\":\"reasoning here\"}}]}\n\n\
                     data: {\"choices\":[{\"delta\":{\"content\":\"</think>answer\"}}]}\n\n\
                     data: [DONE]\n\n";
        let inner = stream::iter(vec![Ok::<bytes::Bytes, reqwest::Error>(
            bytes::Bytes::from(chunk),
        )]);
        let deltas: Vec<Delta> = parse_openai_sse(inner, Duration::from_secs(300))
            .collect()
            .await;
        let content: String = deltas.iter().filter_map(|d| d.content.clone()).collect();
        let reasoning: String = deltas.iter().filter_map(|d| d.reasoning.clone()).collect();
        assert_eq!(content, "answer");
        assert_eq!(reasoning, "reasoning here");
    }

    #[tokio::test]
    async fn think_tag_split_mid_tag_across_sse_chunks_is_still_recognized() {
        // The tag delimiter itself splits across the chunk boundary, not
        // just the reasoning content between tags.
        let chunk = "data: {\"choices\":[{\"delta\":{\"content\":\"<thi\"}}]}\n\n\
                     data: {\"choices\":[{\"delta\":{\"content\":\"nk>secret</th\"}}]}\n\n\
                     data: {\"choices\":[{\"delta\":{\"content\":\"ink>answer\"}}]}\n\n\
                     data: [DONE]\n\n";
        let inner = stream::iter(vec![Ok::<bytes::Bytes, reqwest::Error>(
            bytes::Bytes::from(chunk),
        )]);
        let deltas: Vec<Delta> = parse_openai_sse(inner, Duration::from_secs(300))
            .collect()
            .await;
        let content: String = deltas.iter().filter_map(|d| d.content.clone()).collect();
        let reasoning: String = deltas.iter().filter_map(|d| d.reasoning.clone()).collect();
        assert_eq!(content, "answer");
        assert_eq!(reasoning, "secret");
    }

    #[tokio::test]
    async fn cached_tokens_are_captured_from_prompt_tokens_details() {
        let chunk = "data: {\"choices\":[{\"delta\":{}}],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":20,\"prompt_tokens_details\":{\"cached_tokens\":64}}}\n\ndata: [DONE]\n\n";
        let inner = stream::iter(vec![Ok::<bytes::Bytes, reqwest::Error>(
            bytes::Bytes::from(chunk),
        )]);
        let deltas: Vec<Delta> = parse_openai_sse(inner, Duration::from_secs(300))
            .collect()
            .await;
        let usage = deltas
            .iter()
            .find_map(|d| d.usage.as_ref())
            .expect("expected a Delta carrying usage");
        assert_eq!(usage.get("input_tokens"), Some(&100));
        assert_eq!(usage.get("cache_read_tokens"), Some(&64));
    }

    /// OpenRouter's own figure, with the upstream's added when it bills the
    /// user directly.
    #[tokio::test]
    async fn a_reported_cost_is_kept() {
        for (extra, want) in [
            (r#""cost":0.0125"#, 1_250_000),
            (
                r#""cost":0.001,"is_byok":true,"cost_details":{"upstream_inference_cost":0.02}"#,
                2_100_000,
            ),
        ] {
            let chunk = format!(
                "data: {{\"choices\":[{{\"delta\":{{}}}}],\"usage\":{{\"prompt_tokens\":100,{extra}}}}}\n\n"
            );
            let inner = stream::iter(vec![Ok::<_, reqwest::Error>(bytes::Bytes::from(chunk))]);
            let deltas: Vec<Delta> = parse_openai_sse(inner, Duration::from_secs(300))
                .collect()
                .await;
            let usage = deltas.iter().find_map(|d| d.usage.as_ref()).unwrap();
            assert_eq!(usage[crate::provider::base::COST_KEY], want);
        }
    }

    #[tokio::test]
    async fn llama_server_cache_n_is_the_fallback_for_cached_tokens() {
        let chunk = "data: {\"choices\":[{\"delta\":{}}],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":20},\"timings\":{\"cache_n\":90,\"prompt_n\":10}}\n\ndata: [DONE]\n\n";
        let inner = stream::iter(vec![Ok::<bytes::Bytes, reqwest::Error>(
            bytes::Bytes::from(chunk),
        )]);
        let deltas: Vec<Delta> = parse_openai_sse(inner, Duration::from_secs(300))
            .collect()
            .await;
        let usage = deltas
            .iter()
            .find_map(|d| d.usage.as_ref())
            .expect("expected a Delta carrying usage");
        assert_eq!(usage.get("cache_read_tokens"), Some(&90));
    }

    #[tokio::test]
    async fn finish_reason_survives_a_tool_calling_turn() {
        // The terminal chunk carries `finish_reason: "tool_calls"` alongside
        // an empty delta (the realistic OpenAI shape) — previously this was
        // dropped entirely whenever `tool_call_buf` was non-empty, which is
        // the case on essentially every real tool-calling turn.
        let chunk = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{}\"}}]}}]}\n\n\
                     data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n\
                     data: [DONE]\n\n";
        let inner = stream::iter(vec![Ok::<bytes::Bytes, reqwest::Error>(
            bytes::Bytes::from(chunk),
        )]);
        let deltas: Vec<Delta> = parse_openai_sse(inner, Duration::from_secs(300))
            .collect()
            .await;
        assert!(
            deltas
                .iter()
                .any(|d| d.finish_reason.as_deref() == Some("tool_calls")),
            "expected some Delta to carry finish_reason \"tool_calls\", got {deltas:?}"
        );
    }

    #[tokio::test]
    async fn id_slot_is_included_in_the_request_body_when_provided() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/v1/chat/completions")
            .match_body(mockito::Matcher::PartialJson(
                serde_json::json!({"id_slot": 2}),
            ))
            .with_status(200)
            .with_header("content-type", "text/event-stream")
            .with_body("data: [DONE]\n\n")
            .create_async()
            .await;

        let provider = OpenAICompatibleProvider::new(
            "test",
            crate::config::ProviderConfig {
                base_url: server.url(),
                ..Default::default()
            },
            Arc::new(TailscaleClient::new()),
        );
        let messages = vec![serde_json::json!({"role": "user", "content": "hi"})];
        let stream = provider
            .chat_completion(
                messages.clone(),
                None,
                SamplingParams::default(),
                None,
                Some(2),
                SchemaDirective::None,
            )
            .await
            .unwrap();
        let _: Vec<Delta> = stream.collect().await;

        mock.assert_async().await;
    }

    /// The user's own server gets a reply's reasoning back only when the chat
    /// template it reports keeps it, and is asked once.
    #[tokio::test]
    async fn a_server_that_keeps_reasoning_gets_it_back() {
        for (template, kept) in [
            ("{{ msg['reasoning_content'] }}", true),
            (
                "{% if i > ns.last_query_index %}{{ m.reasoning_content }}",
                false,
            ),
        ] {
            let mut server = mockito::Server::new_async().await;
            let props = server
                .mock("GET", "/props")
                .with_body(serde_json::json!({ "chat_template": template }).to_string())
                .expect(1)
                .create_async()
                .await;
            let bodies = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
            let seen = bodies.clone();
            server
                .mock("POST", "/v1/chat/completions")
                .with_header("content-type", "text/event-stream")
                .with_body_from_request(move |req| {
                    let body = serde_json::from_str(&req.utf8_lossy_body().unwrap()).unwrap();
                    seen.lock().unwrap().push(body);
                    b"data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"why\"}}]}\n\ndata: [DONE]\n\n".to_vec()
                })
                .expect_at_least(1)
                .create_async()
                .await;
            let provider = OpenAICompatibleProvider::new(
                "test",
                crate::config::ProviderConfig {
                    provider_type: "custom_openai".into(),
                    base_url: format!("{}/v1", server.url()),
                    ..Default::default()
                },
                Arc::new(TailscaleClient::new()),
            );
            let chat = SamplingParams {
                own_reasoning: true,
                ..Default::default()
            };
            for _ in 0..2 {
                let messages = vec![
                    serde_json::json!({"role": "user", "content": "hi"}),
                    serde_json::json!({"role": "assistant", "content": "yes",
                        reasoning_echo::WIRE_KEY: [{"type": "plain_reasoning", "field": "reasoning_content", "text": "because"}]}),
                    serde_json::json!({"role": "user", "content": "go on"}),
                ];
                let stream = provider
                    .chat_completion(
                        messages,
                        None,
                        chat.clone(),
                        None,
                        None,
                        SchemaDirective::None,
                    )
                    .await
                    .unwrap();
                let _: Vec<Delta> = stream.collect().await;
            }
            props.assert_async().await;
            assert_eq!(
                provider.echoes_plain_reasoning("m", true).await,
                kept,
                "{template}"
            );
            let run = provider.echoes_plain_reasoning("m", false).await;
            assert!(!run, "never in a cartridge run");
            if kept {
                let bodies = bodies.lock().unwrap();
                assert_eq!(bodies[1]["messages"][1]["reasoning_content"], "because");
            }
        }
    }

    /// The hosted shape goes on the wire verbatim — `provider::schema`
    /// already built it for this dialect.
    #[tokio::test]
    async fn a_response_format_directive_is_written_verbatim() {
        let mut server = mockito::Server::new_async().await;
        let directive = serde_json::json!({
            "type": "json_schema",
            "json_schema": {"name": "response", "strict": true, "schema": {"type": "object"}},
        });
        let mock = server
            .mock("POST", "/v1/chat/completions")
            .match_body(mockito::Matcher::PartialJson(
                serde_json::json!({"response_format": directive}),
            ))
            .with_status(200)
            .with_header("content-type", "text/event-stream")
            .with_body(
                "data: [DONE]

",
            )
            .create_async()
            .await;

        let provider = OpenAICompatibleProvider::new(
            "test",
            crate::config::ProviderConfig {
                base_url: server.url(),
                ..Default::default()
            },
            Arc::new(TailscaleClient::new()),
        );
        let messages = vec![serde_json::json!({"role": "user", "content": "hi"})];
        let stream = provider
            .chat_completion(
                messages.clone(),
                None,
                SamplingParams::default(),
                None,
                None,
                SchemaDirective::ResponseFormat(directive.clone()),
            )
            .await
            .unwrap();
        let _: Vec<Delta> = stream.collect().await;

        mock.assert_async().await;
    }

    /// The wrap-up keeps its tools, so the prompt's front stays cached, and
    /// rules out the call instead.
    #[tokio::test]
    async fn no_tool_calls_keeps_the_tools_and_sends_tool_choice_none() {
        let mut server = mockito::Server::new_async().await;
        let tool = serde_json::json!({
            "type": "function",
            "function": {"name": "lean_web_search", "description": "d", "parameters": {"type": "object", "properties": {}}}
        });
        let mock = server
            .mock("POST", "/v1/chat/completions")
            .match_body(mockito::Matcher::PartialJson(
                serde_json::json!({"tools": [tool.clone()], "tool_choice": "none"}),
            ))
            .with_status(200)
            .with_header("content-type", "text/event-stream")
            .with_body("data: [DONE]\n\n")
            .create_async()
            .await;

        let provider = OpenAICompatibleProvider::new(
            "test",
            crate::config::ProviderConfig {
                base_url: server.url(),
                ..Default::default()
            },
            Arc::new(TailscaleClient::new()),
        );
        let messages = vec![serde_json::json!({"role": "user", "content": "hi"})];
        let sampling = SamplingParams {
            no_tool_calls: true,
            ..Default::default()
        };
        let stream = provider
            .chat_completion(
                messages.clone(),
                Some(vec![tool]),
                sampling,
                None,
                None,
                SchemaDirective::None,
            )
            .await
            .unwrap();
        let _: Vec<Delta> = stream.collect().await;

        mock.assert_async().await;
    }

    /// `Format` names the field Ollama's and llama.cpp's *native* APIs read,
    /// but this method posts to `/v1/chat/completions`, where a top-level
    /// `format` is ignored. Every spelling a self-hosted build might honor is
    /// written — and `strict` is deliberately absent, since neither server
    /// implements OpenAI's strict subset and sending it turns a working
    /// request into a 400.
    #[tokio::test]
    async fn a_self_hosted_schema_is_written_in_every_spelling_and_never_strict() {
        let mut server = mockito::Server::new_async().await;
        let schema = serde_json::json!({"type": "object", "properties": {"a": {"type": "string"}}});
        let mock = server
            .mock("POST", "/v1/chat/completions")
            .match_body(mockito::Matcher::PartialJson(serde_json::json!({
                "format": schema,
                "json_schema": schema,
                "response_format": {
                    "type": "json_schema",
                    "json_schema": {"name": "response", "schema": schema},
                },
            })))
            .with_status(200)
            .with_header("content-type", "text/event-stream")
            .with_body(
                "data: [DONE]

",
            )
            .create_async()
            .await;

        let provider = OpenAICompatibleProvider::new(
            "test",
            crate::config::ProviderConfig {
                base_url: server.url(),
                provider_type: "custom_openai".into(),
                ..Default::default()
            },
            Arc::new(TailscaleClient::new()),
        );
        let messages = vec![serde_json::json!({"role": "user", "content": "hi"})];
        let stream = provider
            .chat_completion(
                messages.clone(),
                None,
                SamplingParams::default(),
                None,
                None,
                SchemaDirective::Format(schema.clone()),
            )
            .await
            .unwrap();
        let _: Vec<Delta> = stream.collect().await;

        mock.assert_async().await;

        // A schema-less JSON ask is the other `Format` shape and must not
        // produce a `json_schema` with a string where an object belongs.
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/v1/chat/completions")
            .match_body(mockito::Matcher::PartialJson(serde_json::json!({
                "response_format": {"type": "json_object"},
            })))
            .with_status(200)
            .with_header("content-type", "text/event-stream")
            .with_body(
                "data: [DONE]

",
            )
            .create_async()
            .await;
        let provider = OpenAICompatibleProvider::new(
            "test",
            crate::config::ProviderConfig {
                base_url: server.url(),
                provider_type: "ollama".into(),
                ..Default::default()
            },
            Arc::new(TailscaleClient::new()),
        );
        let stream = provider
            .chat_completion(
                messages.clone(),
                None,
                SamplingParams::default(),
                None,
                None,
                SchemaDirective::Format(serde_json::json!("json")),
            )
            .await
            .unwrap();
        let _: Vec<Delta> = stream.collect().await;
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn id_slot_is_absent_from_the_request_body_by_default() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/v1/chat/completions")
            .match_body(mockito::Matcher::Json(serde_json::json!({
                "model": OpenAICompatibleProvider::DEFAULT_MODEL,
                "messages": [{"role": "user", "content": "hi"}],
                "stream": true,
                "stream_options": {"include_usage": true},
            })))
            .with_status(200)
            .with_header("content-type", "text/event-stream")
            .with_body("data: [DONE]\n\n")
            .create_async()
            .await;

        let provider = OpenAICompatibleProvider::new(
            "test",
            crate::config::ProviderConfig {
                base_url: server.url(),
                ..Default::default()
            },
            Arc::new(TailscaleClient::new()),
        );
        let messages = vec![serde_json::json!({"role": "user", "content": "hi"})];
        let stream = provider
            .chat_completion(
                messages.clone(),
                None,
                SamplingParams::default(),
                None,
                None,
                SchemaDirective::None,
            )
            .await
            .unwrap();
        let _: Vec<Delta> = stream.collect().await;

        mock.assert_async().await;
    }

    /// Covers `send_preferring_direct`'s "prefer the direct LAN shortcut"
    /// path end-to-end: a `base_url` whose host is a Tailscale address, with
    /// a direct address seeded (see `TailscaleClient::seed_resolved_for_test`
    /// in `network.rs`, which bypasses the real local-Tailscale-API/DNS
    /// lookups the production path uses to find one) — the request must
    /// land on the direct address, never the original. The `base_url` host
    /// (`100.64.1.2`) is never actually dialed in this test: `send_preferring_direct`
    /// returns as soon as the direct attempt succeeds, so it doesn't need to
    /// be a real, reachable address.
    ///
    /// The mirror case — direct fails, falls back to the original Tailscale
    /// address — isn't covered by an HTTP-level test: that fallback request
    /// targets the literal configured `base_url` host, which must itself be
    /// a real Tailscale peer address to exercise `maybe_direct_url` at all,
    /// and there's no way to make that reachable from a unit test without a
    /// real Tailscale network. The fallback *control flow* itself (`if let
    /// Ok(resp) = direct { return Ok(resp) }`, falling through otherwise) is
    /// a two-line, directly-readable guard; `network.rs`'s
    /// `maybe_direct_url_is_none_when_no_direct_address_is_known` covers the
    /// upstream case that makes this function skip the direct attempt
    /// entirely and go straight to the original.
    #[tokio::test]
    async fn send_preferring_direct_prefers_a_reachable_direct_address_over_the_original() {
        let mut direct_server = mockito::Server::new_with_opts_async(mockito::ServerOpts {
            host: "127.0.0.2",
            ..Default::default()
        })
        .await;
        // The direct address is now selected by a cheap reachability probe
        // rather than by firing the real request at it, so the fake has to
        // answer that too.
        let direct_probe = direct_server
            .mock("GET", "/v1/models")
            .with_status(200)
            .with_body("{\"data\":[]}")
            .create_async()
            .await;
        let direct_mock = direct_server
            .mock("POST", "/v1/chat/completions")
            .with_status(200)
            .with_header("content-type", "text/event-stream")
            .with_body("data: [DONE]\n\n")
            .expect(1)
            .create_async()
            .await;

        let direct_port = direct_server
            .host_with_port()
            .rsplit(':')
            .next()
            .unwrap()
            .to_string();

        let tailscale = Arc::new(TailscaleClient::new());
        tailscale.seed_resolved_for_test("100.64.1.2", Some("127.0.0.2".to_string()));

        let provider = OpenAICompatibleProvider::new(
            "test",
            crate::config::ProviderConfig {
                // Never actually dialed — see the doc comment above.
                base_url: format!("http://100.64.1.2:{direct_port}"),
                ..Default::default()
            },
            tailscale,
        );
        let messages = vec![serde_json::json!({"role": "user", "content": "hi"})];
        let stream = provider
            .chat_completion(
                messages.clone(),
                None,
                SamplingParams::default(),
                None,
                None,
                SchemaDirective::None,
            )
            .await
            .unwrap();
        let _: Vec<Delta> = stream.collect().await;

        direct_probe.assert_async().await;
        direct_mock.assert_async().await;
    }

    /// Regression for the request-level `.timeout(DIRECT_CONNECT_TIMEOUT)`
    /// on the direct attempt: a reqwest timeout covers the whole response
    /// body, so every direct/Tailscale SSE stream died at 3s and the
    /// fallback never got to matter. The direct attempt must bound only the
    /// connect phase; a slow-but-healthy body streaming PAST
    /// `DIRECT_CONNECT_TIMEOUT` must complete.
    ///
    /// Uses a raw TCP fake rather than mockito, which can't delay mid-body.
    #[tokio::test]
    async fn send_preferring_direct_does_not_cap_the_sse_body() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            // First connection is the reachability probe (`GET /models`),
            // which the direct path now uses instead of firing the real
            // request twice. Answer it and close.
            {
                let (mut probe, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 8192];
                let _ = probe.read(&mut buf).await;
                let body = "{\"data\":[]}";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                probe.write_all(resp.as_bytes()).await.unwrap();
                probe.flush().await.unwrap();
            }
            let (mut sock, _) = listener.accept().await.unwrap();
            // Read the request head (headers + start of body is fine — we
            // never validate it).
            let mut buf = vec![0u8; 8192];
            let _ = sock.read(&mut buf).await;
            let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n";
            sock.write_all(head.as_bytes()).await.unwrap();
            let chunk = |data: &str| format!("{:x}\r\n{}\r\n", data.len(), data);
            sock.write_all(
                chunk("data: {\"choices\":[{\"delta\":{\"content\":\"Hi\"}}]}\n\n").as_bytes(),
            )
            .await
            .unwrap();
            sock.flush().await.unwrap();
            // Longer than DIRECT_CONNECT_TIMEOUT (3s): the old request-level
            // timeout killed the stream right here.
            tokio::time::sleep(Duration::from_millis(3400)).await;
            sock.write_all(chunk("data: [DONE]\n\n").as_bytes())
                .await
                .unwrap();
            sock.write_all(b"0\r\n\r\n").await.unwrap();
        });

        let tailscale = Arc::new(TailscaleClient::new());
        tailscale.seed_resolved_for_test("100.64.1.2", Some("127.0.0.1".to_string()));
        let provider = OpenAICompatibleProvider::new(
            "test",
            crate::config::ProviderConfig {
                // Host is a "Tailscale" address so the direct path engages;
                // the seeded direct address points at the fake above.
                base_url: format!("http://100.64.1.2:{port}"),
                ..Default::default()
            },
            tailscale,
        );
        let messages = vec![serde_json::json!({"role": "user", "content": "hi"})];
        let stream = provider
            .chat_completion(
                messages.clone(),
                None,
                SamplingParams::default(),
                None,
                None,
                SchemaDirective::None,
            )
            .await
            .unwrap();
        let deltas: Vec<Delta> = stream.collect().await;
        let contents: String = deltas.iter().filter_map(|d| d.content.clone()).collect();
        assert_eq!(contents, "Hi", "the body must stream past the old 3s cap");
    }

    /// A plain, non-Tailscale `base_url` (the common case — everyone not
    /// deliberately pointed at a Tailscale peer) must behave exactly as if
    /// `send_preferring_direct` didn't exist: `maybe_direct_url` returns
    /// `None` immediately (host isn't in the Tailscale CGNAT range) and the
    /// request goes straight to the configured URL, unchanged. Every other
    /// test in this module already exercises this path implicitly (their
    /// `base_url` is always a plain `mockito` `server.url()`, i.e.
    /// `127.0.0.1`); this test names the property explicitly.
    #[tokio::test]
    async fn send_preferring_direct_is_a_pure_pass_through_for_a_non_tailscale_host() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/v1/chat/completions")
            .with_status(200)
            .with_header("content-type", "text/event-stream")
            .with_body("data: [DONE]\n\n")
            .expect(1)
            .create_async()
            .await;

        let provider = OpenAICompatibleProvider::new(
            "test",
            crate::config::ProviderConfig {
                base_url: server.url(),
                ..Default::default()
            },
            Arc::new(TailscaleClient::new()),
        );
        let messages = vec![serde_json::json!({"role": "user", "content": "hi"})];
        let stream = provider
            .chat_completion(
                messages.clone(),
                None,
                SamplingParams::default(),
                None,
                None,
                SchemaDirective::None,
            )
            .await
            .unwrap();
        let _: Vec<Delta> = stream.collect().await;

        mock.assert_async().await;
    }

    /// Regression for the #4 fix, retargeted at `direct_is_reachable`: a
    /// stale direct address that *answers* with a server error must not be
    /// treated as usable — a `500` from a leftover LAN IP after a Tailscale
    /// network change used to become a bogus endpoint failure that killed the
    /// turn even though the tunnel was fine. The tunnel is authoritative.
    #[tokio::test]
    async fn a_server_error_from_a_stale_direct_address_is_not_reachable() {
        let mut stale = mockito::Server::new_with_opts_async(mockito::ServerOpts {
            host: "127.0.0.2",
            ..Default::default()
        })
        .await;
        let stale_mock = stale
            .mock("GET", "/v1/models")
            .with_status(500)
            .expect(1)
            .create_async()
            .await;

        let provider = OpenAICompatibleProvider::new(
            "test",
            crate::config::ProviderConfig::default(),
            Arc::new(TailscaleClient::new()),
        );
        assert!(
            !provider.direct_is_reachable(&stale.url()).await,
            "a 500 from the direct path must not be treated as usable"
        );
        stale_mock.assert_async().await;
    }

    /// Same for a `401` — the IP has been reused by some other service on the
    /// LAN. Fall back to the tunnel rather than surfacing a bogus auth error.
    #[tokio::test]
    async fn an_auth_error_from_a_stale_direct_address_is_not_reachable() {
        let mut stale = mockito::Server::new_with_opts_async(mockito::ServerOpts {
            host: "127.0.0.2",
            ..Default::default()
        })
        .await;
        let stale_mock = stale
            .mock("GET", "/v1/models")
            .with_status(401)
            .expect(1)
            .create_async()
            .await;

        let provider = OpenAICompatibleProvider::new(
            "test",
            crate::config::ProviderConfig::default(),
            Arc::new(TailscaleClient::new()),
        );
        assert!(
            !provider.direct_is_reachable(&stale.url()).await,
            "a 401 from the direct path must not be treated as usable"
        );
        stale_mock.assert_async().await;
    }

    /// A half-open stale address that accepts the TCP connection but never
    /// sends headers must not block the turn for the full 30s
    /// `RESPONSE_HEADERS_TIMEOUT` — the probe is an optimization and is
    /// bounded by `DIRECT_HEADERS_TIMEOUT`.
    #[tokio::test]
    async fn a_silent_direct_address_fails_fast_rather_than_hanging() {
        let listener = tokio::net::TcpListener::bind("127.0.0.2:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (_sock, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(30)).await;
        });

        let provider = OpenAICompatibleProvider::new(
            "test",
            crate::config::ProviderConfig::default(),
            Arc::new(TailscaleClient::new()),
        );
        let started = std::time::Instant::now();
        assert!(
            !provider
                .direct_is_reachable(&format!("http://127.0.0.2:{port}"))
                .await,
            "a silent direct address must fail fast, not hang"
        );
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_secs(5) && elapsed < Duration::from_secs(20),
            "expected the 5s probe budget, took {elapsed:?}"
        );
    }

    /// The bug this replaced: the reachability check *was* the real streaming
    /// POST, abandoned after five seconds. Any model slower than that to its
    /// first token therefore had its whole prompt submitted twice per turn —
    /// once to the direct address, which kept generating for an abandoned
    /// connection, and once to the tunnel. A probe must be a probe: one cheap
    /// GET, and cached, so a second call in the same window costs nothing.
    #[tokio::test]
    async fn the_reachability_probe_is_cheap_and_cached() {
        let mut server = mockito::Server::new_with_opts_async(mockito::ServerOpts {
            host: "127.0.0.2",
            ..Default::default()
        })
        .await;
        // `expect(1)` across two calls is the cache assertion.
        let probe = server
            .mock("GET", "/v1/models")
            .with_status(200)
            .with_body("{\"data\":[]}")
            .expect(1)
            .create_async()
            .await;
        // Never hit: the probe must not be a chat completion.
        let chat = server
            .mock("POST", "/v1/chat/completions")
            .expect(0)
            .create_async()
            .await;

        let provider = OpenAICompatibleProvider::new(
            "test",
            crate::config::ProviderConfig::default(),
            Arc::new(TailscaleClient::new()),
        );
        assert!(provider.direct_is_reachable(&server.url()).await);
        assert!(provider.direct_is_reachable(&server.url()).await);
        probe.assert_async().await;
        chat.assert_async().await;
    }

    #[test]
    fn api_root_appends_v1_only_to_an_unversioned_base() {
        assert_eq!(api_root("http://host:8080"), "http://host:8080/v1");
        assert_eq!(
            api_root("https://api.deepseek.com/"),
            "https://api.deepseek.com/v1"
        );
        assert_eq!(
            api_root("https://box.ts.net/openai"),
            "https://box.ts.net/openai/v1"
        );
        assert_eq!(
            api_root("https://api.z.ai/api/paas/v4"),
            "https://api.z.ai/api/paas/v4"
        );
        assert_eq!(
            api_root("https://api.moonshot.ai/v1/"),
            "https://api.moonshot.ai/v1"
        );
        assert_eq!(
            api_root("https://dashscope-intl.aliyuncs.com/compatible-mode/v1"),
            "https://dashscope-intl.aliyuncs.com/compatible-mode/v1"
        );
        // A host whose name merely looks like a version is not a path.
        assert_eq!(api_root("http://v2"), "http://v2/v1");
        assert_eq!(
            api_root("https://api.example.com/video"),
            "https://api.example.com/video/v1"
        );
    }

    #[test]
    fn the_probe_asks_the_models_endpoint_beside_the_chat_one() {
        // The whole point: `/v1/models`, not `/models`. Against Ollama and
        // vLLM the latter is a 404, which reads as "host unreachable" and
        // silently disables the direct LAN path for every turn.
        assert_eq!(
            models_probe_url("http://100.64.1.2:8080/v1/chat/completions"),
            "http://100.64.1.2:8080/v1/models"
        );
        // A non-standard prefix is preserved rather than guessed at.
        assert_eq!(
            models_probe_url("https://box.ts.net/openai/v1/chat/completions"),
            "https://box.ts.net/openai/v1/models"
        );
        // An unexpected shape falls back to the conventional location, not
        // to the root.
        assert_eq!(
            models_probe_url("http://host:1234/something-else"),
            "http://host:1234/v1/models"
        );
    }

    #[test]
    fn probe_origin_keys_on_scheme_host_and_port() {
        assert_eq!(
            probe_origin("http://100.64.1.2:8080/v1/chat/completions"),
            "http://100.64.1.2:8080"
        );
        assert_eq!(probe_origin("https://box.ts.net/v1"), "https://box.ts.net");
        // Unparseable input still produces a stable key rather than panicking.
        assert_eq!(probe_origin("not a url/"), "not a url");
    }

    #[test]
    fn merge_system_messages_joins_only_the_leading_system_run() {
        // Regression for the KV-prefix-cache breakage: the old code hoisted
        // *every* system message (including `memory`, below) to the front,
        // moving it out of its in-stream tail position. Only the contiguous
        // leading run (persona + tool hints) may be merged; the tail system
        // message must stay exactly where it was, unmerged.
        let messages = vec![
            serde_json::json!({"role": "system", "content": "persona"}),
            serde_json::json!({"role": "system", "content": "tool hints"}),
            serde_json::json!({"role": "user", "content": "hi"}),
            serde_json::json!({"role": "system", "content": "memory"}),
            serde_json::json!({"role": "assistant", "content": "hello"}),
        ];
        let merged = OpenAICompatibleProvider::merge_system_messages(messages.clone());
        assert_eq!(merged.len(), 4);
        // Leading run merged into a single front system block...
        assert_eq!(merged[0]["role"], "system");
        assert_eq!(merged[0]["content"], "persona\n\ntool hints");
        // ...everything else keeps its original position and shape.
        assert_eq!(merged[1]["role"], "user");
        assert_eq!(merged[1]["content"], "hi");
        assert_eq!(merged[2]["role"], "system");
        assert_eq!(merged[2]["content"], "memory");
        assert_eq!(merged[3]["role"], "assistant");
    }

    #[test]
    fn merge_system_messages_leaves_a_system_free_array_untouched() {
        let messages = vec![
            serde_json::json!({"role": "user", "content": "hi"}),
            serde_json::json!({"role": "assistant", "content": "hello"}),
        ];
        let merged = OpenAICompatibleProvider::merge_system_messages(messages.clone());
        assert_eq!(merged, messages);
    }

    #[test]
    fn tail_system_messages_fold_into_their_user_message() {
        // A self-hosted chat template (Qwen3) raises unless the only system
        // message is first. A tail memory block is folded into the user
        // message it precedes, so the conversation before it keeps its place.
        let messages = vec![
            serde_json::json!({"role": "system", "content": "persona"}),
            serde_json::json!({"role": "system", "content": "tool hints"}),
            serde_json::json!({"role": "user", "content": "hi"}),
            serde_json::json!({"role": "assistant", "content": "hello"}),
            serde_json::json!({"role": "system", "content": "memory"}),
            serde_json::json!({"role": "user", "content": "and now?"}),
        ];
        let out = OpenAICompatibleProvider::hoist_all_system_messages(messages.clone());
        assert_eq!(out.len(), 4);
        assert_eq!(out[0]["content"], "persona\n\ntool hints");
        assert_eq!(out[1]["content"], "hi", "earlier history is untouched");
        assert_eq!(out[3]["content"], "memory\n\nand now?");
        assert!(out[1..].iter().all(|m| m["role"] != "system"));
    }

    #[test]
    fn a_trailing_system_message_joins_the_last_user_message() {
        let messages = vec![
            serde_json::json!({"role": "system", "content": "persona"}),
            serde_json::json!({"role": "user", "content": [{"type": "text", "text": "hi"}]}),
            serde_json::json!({"role": "assistant", "content": "hello"}),
            serde_json::json!({"role": "system", "content": "note"}),
        ];
        let out = OpenAICompatibleProvider::hoist_all_system_messages(messages.clone());
        assert_eq!(out.len(), 3);
        assert_eq!(out[1]["content"][1]["text"], "note");
        assert!(out[1..].iter().all(|m| m["role"] != "system"));
    }

    #[test]
    fn stringify_tool_call_arguments_turns_objects_into_json_strings() {
        // The exact shape the agent loop builds and persists: arguments is a
        // parsed JSON object. OpenAI/OpenRouter/Azure reject that with the
        // "expected a string, but got an object" 400.
        let messages = vec![serde_json::json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{
                "id": "call_1",
                "type": "function",
                "function": {
                    "name": "read_file",
                    "arguments": {"path": "a.txt", "lines": 10}
                }
            }]
        })];
        let out = OpenAICompatibleProvider::stringify_tool_call_arguments(messages);
        let args = out[0]["tool_calls"][0]["function"]["arguments"].clone();
        assert!(args.is_string(), "arguments must be a string, got {args}");
        assert_eq!(
            serde_json::from_str::<Value>(args.as_str().unwrap()).unwrap(),
            serde_json::json!({"path": "a.txt", "lines": 10})
        );
    }

    #[test]
    fn stringify_tool_call_arguments_leaves_strings_and_non_assistant_untouched() {
        let messages = vec![
            serde_json::json!({"role": "user", "content": "hi"}),
            serde_json::json!({
                "role": "assistant",
                "content": "ok",
                "tool_calls": [{
                    "id": "call_2",
                    "type": "function",
                    "function": {"name": "t", "arguments": "{\"x\": 1}"}
                }]
            }),
        ];
        let out = OpenAICompatibleProvider::stringify_tool_call_arguments(messages);
        // User message untouched (no tool_calls)...
        assert!(out[0].get("tool_calls").is_none());
        // ...and the already-string arguments are preserved verbatim.
        assert_eq!(
            out[1]["tool_calls"][0]["function"]["arguments"],
            serde_json::json!("{\"x\": 1}")
        );
    }

    #[test]
    fn stringify_tool_call_arguments_tolerates_missing_or_malformed_arguments() {
        let messages = vec![serde_json::json!({
            "role": "assistant",
            "content": "ok",
            "tool_calls": [
                {"id": "a", "type": "function", "function": {"name": "t"}},
                {"id": "b", "type": "function", "function": {"name": "u", "arguments": ""}},
            ]
        })];
        let out = OpenAICompatibleProvider::stringify_tool_call_arguments(messages);
        // Missing arguments key is left absent; empty-string arguments stay a string.
        assert!(out[0]["tool_calls"][0]["function"]
            .get("arguments")
            .is_none());
        assert_eq!(
            out[0]["tool_calls"][1]["function"]["arguments"],
            serde_json::json!("")
        );
    }

    #[tokio::test]
    async fn all_system_messages_are_joined_not_just_the_first() {
        // Backs the fix for chat templates (observed: Qwen's official
        // ChatML/tool-calling template) that only special-case messages[0]
        // (and sometimes [1]) as a mergeable leading system turn and
        // silently drop any system-role message beyond that position —
        // context building layers up to 5 separate system messages, so
        // keeping them as separate array entries meant everything past the
        // first one or two vanished from the model's context on affected
        // backends.
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/v1/chat/completions")
            .match_body(mockito::Matcher::PartialJson(serde_json::json!({
                "messages": [
                    {"role": "system", "content": "persona\n\ntool hints\n\nmemory"},
                    {"role": "user", "content": "hi"},
                ],
            })))
            .with_status(200)
            .with_header("content-type", "text/event-stream")
            .with_body("data: [DONE]\n\n")
            .create_async()
            .await;

        let provider = OpenAICompatibleProvider::new(
            "test",
            crate::config::ProviderConfig {
                base_url: server.url(),
                ..Default::default()
            },
            Arc::new(TailscaleClient::new()),
        );
        let messages = vec![
            serde_json::json!({"role": "system", "content": "persona"}),
            serde_json::json!({"role": "system", "content": "tool hints"}),
            serde_json::json!({"role": "system", "content": "memory"}),
            serde_json::json!({"role": "user", "content": "hi"}),
        ];
        let stream = provider
            .chat_completion(
                messages.clone(),
                None,
                SamplingParams::default(),
                None,
                None,
                SchemaDirective::None,
            )
            .await
            .unwrap();
        let _: Vec<Delta> = stream.collect().await;

        mock.assert_async().await;
    }

    fn provider_at(url: String, provider_type: &str, model: &str) -> OpenAICompatibleProvider {
        OpenAICompatibleProvider::new(
            "p",
            crate::config::ProviderConfig {
                base_url: url,
                provider_type: provider_type.into(),
                model: model.into(),
                hosted: Some(true),
                ..Default::default()
            },
            Arc::new(TailscaleClient::new()),
        )
    }

    /// Claude behind OpenRouter: marked for caching, pinned to one route by
    /// the chat's key, and handed its signed reasoning back.
    #[tokio::test]
    async fn an_openrouter_chat_is_marked_pinned_and_keeps_its_reasoning() {
        let mut server = mockito::Server::new_async().await;
        let mark = serde_json::json!({"type": "ephemeral"});
        let details =
            serde_json::json!([{"type": "reasoning.text", "text": "plan", "signature": "s"}]);
        let mock = server
            .mock("POST", "/v1/chat/completions")
            .match_body(mockito::Matcher::PartialJson(serde_json::json!({
                "session_id": "k",
                "messages": [
                    {"role": "system", "content": [{"type": "text", "text": "persona", "cache_control": mark}]},
                    {"role": "user", "content": "q"},
                    {"role": "assistant", "content": "a", "reasoning_details": details},
                    {"role": "user", "content": [{"type": "text", "text": "q2", "cache_control": mark}]},
                ],
            })))
            .with_status(200)
            .with_header("content-type", "text/event-stream")
            .with_body(concat!(
                "data: {\"choices\":[{\"delta\":{\"reasoning\":\"ne\",\"reasoning_details\":[{\"type\":\"reasoning.text\",\"index\":0,\"text\":\"ne\"}]}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"reasoning\":\"xt\",\"reasoning_details\":[{\"type\":\"reasoning.text\",\"index\":0,\"text\":\"xt\"}]}}]}\n\n",
                "data: [DONE]\n\n"
            ))
            .create_async()
            .await;
        let p = provider_at(server.url(), "openrouter", "anthropic/claude-x");
        let messages = vec![
            serde_json::json!({"role": "system", "content": "persona"}),
            serde_json::json!({"role": "user", "content": "q"}),
            serde_json::json!({"role": "assistant", "content": "a", "reasoning_blocks": details}),
            serde_json::json!({"role": "user", "content": "q2"}),
        ];
        let sampling = SamplingParams {
            session_key: Some("k".into()),
            ..Default::default()
        };
        let out: Vec<Delta> = p
            .chat_completion(
                messages.clone(),
                None,
                sampling,
                None,
                None,
                SchemaDirective::None,
            )
            .await
            .unwrap()
            .collect()
            .await;
        mock.assert_async().await;
        let blocks: Vec<_> = out
            .iter()
            .filter_map(|d| d.reasoning_blocks.clone())
            .collect();
        assert_eq!(
            blocks,
            [vec![
                serde_json::json!({"type": "reasoning.text", "index": 0, "text": "next"})
            ]]
        );
    }

    /// DeepSeek gets its reasoning text back; a service that refuses it is
    /// asked again without, and not offered it a second time.
    #[tokio::test]
    async fn refused_reasoning_is_left_out_from_then_on() {
        let mut server = mockito::Server::new_async().await;
        let refused = server
            .mock("POST", "/v1/chat/completions")
            .match_body(mockito::Matcher::PartialJson(serde_json::json!({
                "messages": [{"role": "assistant", "reasoning_content": "plan"}],
            })))
            .with_status(400)
            .with_body("{\"error\":{\"message\":\"unknown field reasoning_content\"}}")
            .expect(1)
            .create_async()
            .await;
        let plain = server
            .mock("POST", "/v1/chat/completions")
            .match_body(mockito::Matcher::Json(serde_json::json!({
                "model": "deepseek-x",
                "messages": [{"role": "assistant", "content": "a"}],
                "stream": true,
                "stream_options": {"include_usage": true},
            })))
            .with_status(200)
            .with_header("content-type", "text/event-stream")
            .with_body("data: [DONE]\n\n")
            .expect(2)
            .create_async()
            .await;
        let p = provider_at(server.url(), "custom_openai", "deepseek-x");
        let messages = vec![serde_json::json!({
            "role": "assistant", "content": "a",
            "reasoning_blocks": [{"type": "plain_reasoning", "field": "reasoning_content", "text": "plan"}],
        })];
        for _ in 0..2 {
            let _ = p
                .chat_completion(
                    messages.clone(),
                    None,
                    SamplingParams::default(),
                    None,
                    None,
                    SchemaDirective::None,
                )
                .await
                .unwrap();
        }
        refused.assert_async().await;
        plain.assert_async().await;
    }
}
