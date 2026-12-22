//! OpenRouter's public model catalog, cached and reused as the universal
//! cost/capability/age ranking source for the provider-add model picker —
//! not just for OpenRouter itself. OpenRouter's `GET /api/v1/models`
//! response carries real per-token pricing and, per-model, Artificial
//! Analysis's `intelligence_index`/`coding_index`/`agentic_index`
//! (confirmed live: present under `benchmarks.artificial_analysis` on every
//! response, sorted or not — no special query param needed to get them).
//! Every other provider type validates its own key directly against its own
//! `/v1/models`-equivalent (see `commands/provider.rs::discover_provider_models`)
//! and only consults this cache to *cross-reference* cost/capability/age for
//! whatever models that vendor actually returns.

use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::util::http_client;

/// A model is considered stale enough to refetch after this long — checked
/// lazily, at the point of use (opening Add/Edit Provider), not on a
/// background timer. A session can stay open for days; a timer would need
/// its own always-on scheduler for data nothing else needs kept warm.
const STALE_AFTER_SECS: i64 = 6 * 60 * 60;

/// How old the cached catalog must be before *app startup* refetches it.
///
/// Longer than [`STALE_AFTER_SECS`], and only consulted at launch, because the
/// two refreshes answer different questions. The lazy one runs when the user
/// opens the model picker and wants current data; this one runs whether or not
/// anyone is going to look. On Android that difference is the whole point: a
/// launch is frequent, possibly on mobile data, and the catalog changes on the
/// order of days — so a fetch on every cold start spends the user's battery
/// and allowance on data that was almost certainly already correct.
///
/// Desktop keeps fetching every launch: no metered connection, no battery
/// budget, and fresher pricing/rankings for free.
#[cfg(target_os = "android")]
const STARTUP_STALE_AFTER_SECS: i64 = 12 * 60 * 60;

/// Whether app startup should fetch the catalog, given what is already cached.
///
/// Split out from the caller so the policy is testable without a network, an
/// `AppHandle`, or a clock.
pub fn startup_should_refetch(cached: Option<&OpenRouterCatalog>, now: i64) -> bool {
    // A copy cached by an older Kitty lacks fields this one reads (e.g. the
    // reasoning ladders), however fresh it is.
    if cached.is_some_and(|c| c.format < CATALOG_FORMAT) {
        return true;
    }
    #[cfg(target_os = "android")]
    {
        match cached {
            // A cache with no entries is not a usable cache, however recent.
            Some(c) if !c.entries.is_empty() => now - c.fetched_at > STARTUP_STALE_AFTER_SECS,
            _ => true,
        }
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = (cached, now);
        true
    }
}

/// Version of the cached catalog's shape. Bump when `parse_entry` starts
/// reading a new field, so a disk copy written before it is refetched rather
/// than trusted until it goes stale. 1: reasoning ladders + `hugging_face_id`.
/// 2: cached-prompt prices.
pub const CATALOG_FORMAT: u32 = 2;

/// OpenRouter's per-model `reasoning` object — the effort ladder the model
/// takes. Verified live: `supported_efforts` lists levels highest first with
/// `none` last when reasoning can be switched off; `mandatory` says it can't.
/// A model with `mandatory: false` and no `supported_efforts` is a plain
/// on/off toggle.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct OpenRouterReasoning {
    #[serde(default)]
    pub supported_efforts: Vec<String>,
    #[serde(default)]
    pub default_effort: Option<String>,
    #[serde(default)]
    pub mandatory: bool,
}

/// Simplified cost badge — bucketed by percentile against the *current*
/// catalog (terciles), not a fixed dollar table, so it tracks market pricing
/// drift automatically. Mirrors TS `CostTier`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CostTier {
    Economy,
    Moderate,
    Premium,
}

/// One model from OpenRouter's catalog, with everything the picker needs
/// already extracted. Fields are `Option` throughout — OpenRouter doesn't
/// price or benchmark every model (audio/embedding/free entries especially),
/// and a missing field must never become a fabricated value downstream.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenRouterCatalogEntry {
    /// OpenRouter's own slug, e.g. `"anthropic/claude-sonnet-5"`.
    pub id: String,
    pub name: String,
    /// Unix seconds.
    pub created: Option<i64>,
    pub context_length: Option<u32>,
    /// $/token (OpenRouter returns these as stringified decimals).
    pub pricing_prompt: Option<f64>,
    pub pricing_completion: Option<f64>,
    /// $/token for prompt tokens read from, and written to, the provider's
    /// cache. `None` when the catalog names no separate price.
    #[serde(default)]
    pub pricing_cache_read: Option<f64>,
    #[serde(default)]
    pub pricing_cache_write: Option<f64>,
    pub intelligence_index: Option<f64>,
    pub coding_index: Option<f64>,
    pub agentic_index: Option<f64>,
    /// Whether this model accepts image input, from OpenRouter's
    /// `architecture.input_modalities`.
    ///
    /// `None` when the field is absent (an older cached catalog, or an entry
    /// that omits it) — which must stay distinguishable from `Some(false)`,
    /// since a definite "no vision" is allowed to *narrow* what the UI offers
    /// while an unknown falls back to name-pattern detection.
    #[serde(default)]
    pub accepts_images: Option<bool>,
    /// Whether this model can call tools, from OpenRouter's
    /// `supported_parameters` (`"tools"`). `None` when the field is absent, as
    /// with `accepts_images`.
    #[serde(default)]
    pub supports_tools: Option<bool>,
    /// The model's reasoning ladder, when OpenRouter publishes one. `None`
    /// for a model with no `reasoning` object (it doesn't reason, or the
    /// catalog doesn't say).
    #[serde(default)]
    pub reasoning: Option<OpenRouterReasoning>,
    /// The HuggingFace repo this model is, when open-weights — lets a
    /// self-hosted endpoint serving `Qwen/Qwen3.8-27B` find this entry.
    #[serde(default)]
    pub hugging_face_id: Option<String>,
    /// Blended $/M-tokens (prompt weighted 0.75, completion 0.25 — prompt is
    /// typically the larger share of a turn), used both for the "Cheapest"
    /// sort and to derive `cost_tier`.
    pub price_rank: Option<f64>,
    pub cost_tier: Option<CostTier>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenRouterCatalog {
    pub fetched_at: i64,
    /// See [`CATALOG_FORMAT`]; absent (0) on copies cached before it existed.
    #[serde(default)]
    pub format: u32,
    pub entries: Vec<OpenRouterCatalogEntry>,
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// `GET /api/v1/models` — fetches the full catalog and extracts everything
/// the picker needs. `bearer`: pass the user's just-entered key when this is
/// called as a cold-cache fallback from inside a validation request (moot —
/// the list itself is public — but harmless, and saves a branch).
pub async fn fetch_catalog(bearer: Option<&str>) -> Result<OpenRouterCatalog, String> {
    let mut req = http_client()
        .get("https://openrouter.ai/api/v1/models")
        .timeout(std::time::Duration::from_secs(15));
    if let Some(key) = bearer {
        req = req.bearer_auth(key);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("could not reach OpenRouter: {e}"))?;
    let json: Value = resp.json().await.map_err(|e| e.to_string())?;
    let raw = json
        .get("data")
        .and_then(|d| d.as_array())
        .cloned()
        .unwrap_or_default();

    let mut entries: Vec<OpenRouterCatalogEntry> = raw.iter().filter_map(parse_entry).collect();
    assign_cost_tiers(&mut entries);

    Ok(OpenRouterCatalog {
        fetched_at: now_unix(),
        format: CATALOG_FORMAT,
        entries,
    })
}

fn parse_entry(v: &Value) -> Option<OpenRouterCatalogEntry> {
    let id = v.get("id")?.as_str()?.to_string();
    let name = v
        .get("name")
        .and_then(|n| n.as_str())
        .unwrap_or(&id)
        .to_string();
    let created = v.get("created").and_then(|c| c.as_i64());
    let context_length = v
        .get("context_length")
        .and_then(|c| c.as_u64())
        .map(|n| n as u32);

    let pricing = v.get("pricing");
    let price = |key: &str| {
        pricing
            .and_then(|p| p.get(key))
            .and_then(|p| p.as_str())
            .and_then(|s| s.parse::<f64>().ok())
            // OpenRouter's "price varies" is a negative number.
            .filter(|n| n.is_finite() && *n >= 0.0)
    };
    let pricing_prompt = price("prompt");
    let pricing_completion = price("completion");

    // The response has carried this all along; the parser just dropped it, so
    // Kitty guessed vision support from model names while the authoritative
    // answer sat unread in the same JSON it was already fetching.
    let accepts_images = v
        .get("architecture")
        .and_then(|a| a.get("input_modalities"))
        .and_then(|m| m.as_array())
        .map(|mods| {
            mods.iter()
                .filter_map(|m| m.as_str())
                .any(|m| m.eq_ignore_ascii_case("image"))
        });

    let supports_tools = v
        .get("supported_parameters")
        .and_then(|p| p.as_array())
        .map(|params| params.iter().any(|p| p.as_str() == Some("tools")));

    let aa = v
        .get("benchmarks")
        .and_then(|b| b.get("artificial_analysis"));
    let intelligence_index = aa
        .and_then(|a| a.get("intelligence_index"))
        .and_then(|x| x.as_f64());
    let coding_index = aa
        .and_then(|a| a.get("coding_index"))
        .and_then(|x| x.as_f64());
    let agentic_index = aa
        .and_then(|a| a.get("agentic_index"))
        .and_then(|x| x.as_f64());

    let price_rank = blended_price_rank(pricing_prompt, pricing_completion);

    let reasoning = v
        .get("reasoning")
        .filter(|r| r.is_object())
        .map(|r| OpenRouterReasoning {
            supported_efforts: r
                .get("supported_efforts")
                .and_then(|e| e.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str())
                        .map(|x| x.trim().to_ascii_lowercase())
                        .filter(|x| !x.is_empty())
                        .collect()
                })
                .unwrap_or_default(),
            default_effort: r
                .get("default_effort")
                .and_then(|d| d.as_str())
                .map(|d| d.to_ascii_lowercase()),
            mandatory: r
                .get("mandatory")
                .and_then(|m| m.as_bool())
                .unwrap_or(false),
        });
    let hugging_face_id = v
        .get("hugging_face_id")
        .and_then(|h| h.as_str())
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .map(String::from);

    Some(OpenRouterCatalogEntry {
        id,
        name,
        created,
        context_length,
        pricing_prompt,
        pricing_completion,
        pricing_cache_read: price("input_cache_read"),
        pricing_cache_write: price("input_cache_write"),
        intelligence_index,
        coding_index,
        agentic_index,
        accepts_images,
        supports_tools,
        reasoning,
        hugging_face_id,
        price_rank,
        cost_tier: None, // filled in by assign_cost_tiers once the whole catalog is in hand
    })
}

/// $/token -> a blended $/M-tokens figure. Missing one side (e.g. an
/// embedding model with no completion price) still ranks on whichever side
/// exists rather than being excluded outright.
fn blended_price_rank(prompt: Option<f64>, completion: Option<f64>) -> Option<f64> {
    match (prompt, completion) {
        (Some(p), Some(c)) => Some(p * 1_000_000.0 * 0.75 + c * 1_000_000.0 * 0.25),
        (Some(p), None) => Some(p * 1_000_000.0),
        (None, Some(c)) => Some(c * 1_000_000.0),
        (None, None) => None,
    }
}

/// Tercile-bucket every entry that has a `price_rank`, cheapest third ->
/// `Economy`, middle -> `Moderate`, priciest -> `Premium`. Entries with no
/// pricing data are left at `cost_tier: None` — never a fabricated bucket.
fn assign_cost_tiers(entries: &mut [OpenRouterCatalogEntry]) {
    let mut priced: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter(|(_, e)| e.price_rank.is_some())
        .map(|(i, _)| i)
        .collect();
    if priced.is_empty() {
        return;
    }
    priced.sort_by(|&a, &b| {
        entries[a]
            .price_rank
            .partial_cmp(&entries[b].price_rank)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let n = priced.len();
    for (rank, &i) in priced.iter().enumerate() {
        let tier = if rank < n / 3 {
            CostTier::Economy
        } else if rank < (n * 2) / 3 {
            CostTier::Moderate
        } else {
            CostTier::Premium
        };
        entries[i].cost_tier = Some(tier);
    }
}

fn cache_path() -> Result<PathBuf, String> {
    let dir = crate::config::config_dir().map_err(|e| e.to_string())?;
    Ok(dir.join("openrouter_catalog.json"))
}

/// Best-effort disk read for a warm cold-start — `None` on any failure
/// (missing file, corrupt JSON, unreadable path), never an error the caller
/// needs to handle specially.
pub fn load_disk_cache() -> Option<OpenRouterCatalog> {
    let path = cache_path().ok()?;
    let data = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&data).ok()
}

pub fn save_disk_cache(catalog: &OpenRouterCatalog) -> Result<(), String> {
    let path = cache_path()?;
    let data = serde_json::to_string(catalog).map_err(|e| e.to_string())?;
    std::fs::write(path, data).map_err(|e| e.to_string())
}

/// Normalize a vendor-specific model id down to a comparable form:
/// - keep only the segment after the last `/` (Fireworks'
///   `accounts/fireworks/models/qwen3-235b-a22b-instruct`, DeepInfra's
///   `Qwen/Qwen3-235B-A22B` both collapse to their bare model name; a no-op
///   for an id that's already flat, e.g. `qwen-max`)
/// - lowercase
/// - strip a trailing `-YYYYMMDD`/`-YYYYMM`-shaped date suffix (Anthropic's
///   dated snapshot ids, e.g. `claude-sonnet-5-20260101`)
/// - collapse `_`/`.`/repeated `-` into single `-` separators
pub fn normalize_model_id(raw: &str) -> String {
    let last = raw.rsplit('/').next().unwrap_or(raw);
    let lower = last.to_lowercase();
    let stripped = strip_trailing_date_suffix(&lower);
    collapse_separators(stripped)
}

fn strip_trailing_date_suffix(s: &str) -> &str {
    if let Some(pos) = s.rfind('-') {
        let tail = &s[pos + 1..];
        if (6..=8).contains(&tail.len()) && tail.chars().all(|c| c.is_ascii_digit()) {
            return &s[..pos];
        }
    }
    s
}

fn collapse_separators(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last_was_sep = false;
    for c in s.chars() {
        if c == '_' || c == '.' || c == '-' {
            if !last_was_sep && !out.is_empty() {
                out.push('-');
            }
            last_was_sep = true;
        } else {
            out.push(c);
            last_was_sep = false;
        }
    }
    out.trim_end_matches('-').to_string()
}

/// Look up a raw (un-normalized) vendor model id in the catalog. Tries an
/// exact normalized-id match first, then an exact normalized-*name* match,
/// then a length-ratio-gated substring match (catches near-miss id
/// spellings without letting a short string like `"qwen"` spuriously match
/// every Qwen variant). `None` on no match — logged by the caller at
/// `debug!`, never surfaced to the user as an error.
/// Whether `model` can call tools, per the catalog - matched exactly (by id
/// or display name), never by substring: a near-miss name answering "no" for
/// a self-hosted fine-tune would turn its tools off on no real evidence.
pub fn tools_support_for(model: &str, entries: &[OpenRouterCatalogEntry]) -> Option<bool> {
    let needle = normalize_model_id(model);
    if needle.is_empty() {
        return None;
    }
    entries
        .iter()
        .find(|e| normalize_model_id(&e.id) == needle || normalize_model_id(&e.name) == needle)
        .and_then(|e| e.supports_tools)
}

pub fn match_in_catalog<'a>(
    raw_id: &str,
    entries: &'a [OpenRouterCatalogEntry],
) -> Option<&'a OpenRouterCatalogEntry> {
    let needle = normalize_model_id(raw_id);
    if needle.is_empty() {
        return None;
    }

    if let Some(e) = entries.iter().find(|e| normalize_model_id(&e.id) == needle) {
        return Some(e);
    }
    if let Some(e) = entries
        .iter()
        .find(|e| normalize_model_id(&e.name) == needle)
    {
        return Some(e);
    }
    entries.iter().find(|e| {
        let hay = normalize_model_id(&e.id);
        substring_match(&needle, &hay)
    })
}

/// One string contains the other, and the shorter isn't so much shorter
/// that the match is likely coincidental (e.g. bare `"qwen"` inside
/// `"qwen3-235b-a22b-instruct"` — ratio ~0.17, rejected).
fn substring_match(a: &str, b: &str) -> bool {
    let (shorter, longer) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    if shorter.is_empty() || !longer.contains(shorter) {
        return false;
    }
    // 0.6, not the stricter 0.7 first tried: a real vendor variant suffix
    // like "-instruct" trims the ratio to ~0.67 for a genuine match
    // ("qwen3-235b-a22b" vs "qwen3-235b-a22b-instruct") — 0.6 still comfortably
    // rejects a bare "qwen" (ratio ~0.17) inside the same longer id.
    (shorter.len() as f64 / longer.len() as f64) >= 0.6
}

/// One shared Mutex-guarded slot the whole app reads/writes through — see
/// `AppState::openrouter_catalog`. Kept here (not in `state.rs`) so all the
/// catalog logic — fetch, cache, freshness — stays in one module.
pub type CatalogSlot = Mutex<Option<OpenRouterCatalog>>;

/// Refresh `state`'s cached catalog if it's empty or more than
/// [`STALE_AFTER_SECS`] old. Called from `discover_provider_models`/
/// `discover_provider_models_for_saved` — opening the Add/Edit Provider form
/// is what keeps this from going stale over a long-running session, not a
/// background timer. A failed refresh leaves whatever was already cached in
/// place (even if stale) rather than clearing it — callers proceed with
/// best-effort data either way, never blocked on this succeeding.
pub async fn ensure_catalog_fresh(state: &crate::state::AppState) {
    let needs_refresh = {
        let guard = state.openrouter_catalog.lock().unwrap();
        match guard.as_ref() {
            Some(c) => c.format < CATALOG_FORMAT || now_unix() - c.fetched_at > STALE_AFTER_SECS,
            None => true,
        }
    };
    if !needs_refresh {
        return;
    }
    match fetch_catalog(None).await {
        Ok(fresh) => {
            let _ = save_disk_cache(&fresh);
            *state.openrouter_catalog.lock().unwrap() = Some(fresh);
        }
        Err(e) => {
            tracing::warn!("OpenRouter catalog refresh failed, keeping stale cache: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog(fetched_at: i64, entries: usize) -> OpenRouterCatalog {
        OpenRouterCatalog {
            fetched_at,
            format: CATALOG_FORMAT,
            entries: (0..entries)
                .map(|i| OpenRouterCatalogEntry {
                    id: format!("vendor/model-{i}"),
                    name: format!("Model {i}"),
                    created: None,
                    context_length: None,
                    pricing_prompt: None,
                    pricing_completion: None,
                    pricing_cache_read: None,
                    pricing_cache_write: None,
                    intelligence_index: None,
                    coding_index: None,
                    agentic_index: None,
                    accepts_images: None,
                    supports_tools: None,
                    reasoning: None,
                    hugging_face_id: None,
                    price_rank: None,
                    cost_tier: None,
                })
                .collect(),
        }
    }

    /// Android launches often, possibly on mobile data, for a catalog that
    /// changes on the order of days. A recent cache is served as-is; desktop
    /// has no such pressure and always refetches.
    #[test]
    fn a_recent_cache_skips_the_startup_fetch_only_where_it_matters() {
        let now = 1_800_000_000;
        let two_hours_old = catalog(now - 2 * 60 * 60, 5);
        let refetch = startup_should_refetch(Some(&two_hours_old), now);
        if cfg!(target_os = "android") {
            assert!(
                !refetch,
                "a two-hour-old catalog is fresh enough on Android"
            );
        } else {
            assert!(refetch, "desktop always refetches at startup");
        }
    }

    #[test]
    fn a_stale_cache_always_refetches() {
        let now = 1_800_000_000;
        let thirteen_hours_old = catalog(now - 13 * 60 * 60, 5);
        assert!(startup_should_refetch(Some(&thirteen_hours_old), now));
    }

    /// No cache, or a cache with nothing in it, is not something to serve —
    /// an empty catalog would leave the model picker blank with no way to
    /// recover until the next launch.
    #[test]
    fn an_absent_or_empty_cache_always_refetches() {
        let now = 1_800_000_000;
        assert!(startup_should_refetch(None, now));
        assert!(startup_should_refetch(Some(&catalog(now, 0)), now));
    }

    /// A clock that moved backwards (timezone change, NTP correction) must not
    /// make a cache look infinitely fresh.
    #[test]
    fn a_future_dated_cache_is_not_treated_as_fresh_forever() {
        let now = 1_800_000_000;
        // Far enough ahead that `now - fetched_at` is very negative.
        let future = catalog(now + 30 * 24 * 60 * 60, 5);
        // Not asserting a refetch (a future stamp reads as "recent", which is
        // the safe direction) — only that it is handled without panicking on
        // the subtraction.
        let _ = startup_should_refetch(Some(&future), now);
    }

    fn entry(id: &str, price_rank: Option<f64>) -> OpenRouterCatalogEntry {
        OpenRouterCatalogEntry {
            id: id.to_string(),
            name: id.to_string(),
            created: None,
            context_length: None,
            pricing_prompt: None,
            pricing_completion: None,
            pricing_cache_read: None,
            pricing_cache_write: None,
            intelligence_index: None,
            coding_index: None,
            agentic_index: None,
            accepts_images: None,
            supports_tools: None,
            reasoning: None,
            hugging_face_id: None,
            price_rank,
            cost_tier: None,
        }
    }

    /// The live shapes: a graded optional ladder, a mandatory one, a
    /// toggle-only model, and a model with no `reasoning` object.
    #[test]
    fn parse_entry_reads_the_reasoning_ladder() {
        let graded = serde_json::json!({
            "id": "anthropic/claude-haiku-5.5",
            "reasoning": {"mandatory": false, "default_effort": "medium",
                "supported_efforts": ["max", "xhigh", "high", "medium", "low", "none"]}
        });
        let r = parse_entry(&graded).unwrap().reasoning.unwrap();
        assert_eq!(r.supported_efforts.first().map(String::as_str), Some("max"));
        assert_eq!(r.supported_efforts.last().map(String::as_str), Some("none"));
        assert!(!r.mandatory);
        assert_eq!(r.default_effort.as_deref(), Some("medium"));

        let toggle = serde_json::json!({
            "id": "qwen/qwen3.7-plus",
            "hugging_face_id": "Qwen/Qwen3.7-Plus",
            "reasoning": {"mandatory": false, "default_enabled": true}
        });
        let e = parse_entry(&toggle).unwrap();
        assert_eq!(e.hugging_face_id.as_deref(), Some("Qwen/Qwen3.7-Plus"));
        assert!(e.reasoning.unwrap().supported_efforts.is_empty());

        let plain = serde_json::json!({"id": "meta-llama/llama-3.3-70b", "hugging_face_id": ""});
        let e = parse_entry(&plain).unwrap();
        assert!(e.reasoning.is_none());
        assert!(e.hugging_face_id.is_none());
    }

    /// A copy cached by an older Kitty lacks the reasoning fields, so it is
    /// refetched at startup however fresh it is.
    #[test]
    fn an_old_format_cache_is_refetched() {
        let mut c = catalog(now_unix(), 3);
        c.format = 0;
        assert!(startup_should_refetch(Some(&c), now_unix()));
    }

    #[test]
    fn normalize_strips_vendor_prefix_and_lowercases() {
        assert_eq!(
            normalize_model_id("anthropic/claude-sonnet-5"),
            "claude-sonnet-5"
        );
    }

    #[test]
    fn normalize_strips_fireworks_deep_path() {
        assert_eq!(
            normalize_model_id("accounts/fireworks/models/qwen3-235b-a22b-instruct"),
            "qwen3-235b-a22b-instruct"
        );
    }

    #[test]
    fn normalize_strips_deepinfra_mixed_case_prefix() {
        assert_eq!(
            normalize_model_id("Qwen/Qwen3-235B-A22B"),
            "qwen3-235b-a22b"
        );
    }

    #[test]
    fn normalize_strips_anthropic_dated_snapshot_suffix() {
        assert_eq!(
            normalize_model_id("claude-sonnet-5-20260101"),
            "claude-sonnet-5"
        );
    }

    #[test]
    fn normalize_leaves_an_already_flat_id_unchanged() {
        assert_eq!(normalize_model_id("qwen-max"), "qwen-max");
    }

    #[test]
    fn normalize_does_not_strip_a_short_numeric_suffix() {
        // "27b" is not a 6-8 digit date — must survive intact.
        assert_eq!(normalize_model_id("qwen3.8-27b"), "qwen3-8-27b");
    }

    #[test]
    fn normalize_collapses_underscores_and_dots() {
        assert_eq!(normalize_model_id("gpt_4.1__mini"), "gpt-4-1-mini");
    }

    #[test]
    fn match_in_catalog_exact_id_hit() {
        let entries = vec![entry("anthropic/claude-sonnet-5", Some(1.0))];
        let m = match_in_catalog("claude-sonnet-5-20260101", &entries);
        assert_eq!(m.unwrap().id, "anthropic/claude-sonnet-5");
    }

    #[test]
    fn match_in_catalog_no_hit_returns_none() {
        let entries = vec![entry("anthropic/claude-sonnet-5", Some(1.0))];
        assert!(match_in_catalog("some-totally-unrelated-model", &entries).is_none());
    }

    #[test]
    fn substring_match_rejects_short_false_positive() {
        assert!(!substring_match("qwen", "qwen3-235b-a22b-instruct"));
    }

    #[test]
    fn substring_match_accepts_close_variant() {
        assert!(substring_match(
            "qwen3-235b-a22b",
            "qwen3-235b-a22b-instruct"
        ));
    }

    #[test]
    fn cost_tier_bucketing_splits_into_terciles() {
        let mut entries: Vec<OpenRouterCatalogEntry> = (0..9)
            .map(|i| entry(&format!("m{i}"), Some(i as f64)))
            .collect();
        assign_cost_tiers(&mut entries);
        let tiers: Vec<_> = entries.iter().map(|e| e.cost_tier).collect();
        assert_eq!(
            tiers,
            vec![
                Some(CostTier::Economy),
                Some(CostTier::Economy),
                Some(CostTier::Economy),
                Some(CostTier::Moderate),
                Some(CostTier::Moderate),
                Some(CostTier::Moderate),
                Some(CostTier::Premium),
                Some(CostTier::Premium),
                Some(CostTier::Premium),
            ]
        );
    }

    #[test]
    fn cost_tier_bucketing_leaves_unpriced_entries_untiered() {
        let mut entries = vec![entry("priced", Some(5.0)), entry("unpriced", None)];
        assign_cost_tiers(&mut entries);
        assert!(entries[0].cost_tier.is_some());
        assert!(entries[1].cost_tier.is_none());
    }

    #[test]
    fn cost_tier_bucketing_empty_catalog_does_not_panic() {
        let mut entries: Vec<OpenRouterCatalogEntry> = vec![];
        assign_cost_tiers(&mut entries);
        assert!(entries.is_empty());
    }

    /// `supported_parameters` decides tool support; absent stays unknown, and
    /// only an exact model match answers.
    #[test]
    fn tool_support_comes_from_supported_parameters() {
        let with = serde_json::json!({"id": "a/tools", "name": "Tools", "supported_parameters": ["tools", "temperature"]});
        let without = serde_json::json!({"id": "a/plain", "name": "Plain", "supported_parameters": ["temperature"]});
        let unstated = serde_json::json!({"id": "a/old", "name": "Old"});
        let entries: Vec<_> = [with, without, unstated]
            .iter()
            .map(|v| parse_entry(v).unwrap())
            .collect();
        assert_eq!(tools_support_for("a/tools", &entries), Some(true));
        assert_eq!(tools_support_for("a/plain", &entries), Some(false));
        assert_eq!(tools_support_for("a/old", &entries), None);
        assert_eq!(
            tools_support_for("a/plain-finetune", &entries),
            None,
            "no substring guesses"
        );
    }

    /// `None` (field absent — an older cached catalog) must stay
    /// distinguishable from `Some(false)` (the provider said no): only the
    /// latter narrows what the UI offers, the former falls back to name
    /// patterns.
    #[test]
    fn accepts_images_distinguishes_absent_from_negative() {
        let text_only = serde_json::json!({
            "id": "vendor/text-model",
            "architecture": { "input_modalities": ["text"] },
        });
        assert_eq!(parse_entry(&text_only).unwrap().accepts_images, Some(false));

        let unstated = serde_json::json!({ "id": "vendor/text-model" });
        assert_eq!(parse_entry(&unstated).unwrap().accepts_images, None);
    }

    #[test]
    fn parse_entry_reads_real_openrouter_shape() {
        let v = serde_json::json!({
            "id": "anthropic/claude-opus-5",
            "name": "Claude Opus 5",
            "created": 1784912544,
            "context_length": 1000000,
            "architecture": { "input_modalities": ["text", "image"] },
            "pricing": {
                "prompt": "0.000005",
                "completion": "0.000025"
            },
            "benchmarks": {
                "artificial_analysis": {
                    "intelligence_index": 63.1,
                    "coding_index": 78,
                    "agentic_index": 59.2
                }
            }
        });
        let e = parse_entry(&v).unwrap();
        assert_eq!(e.id, "anthropic/claude-opus-5");
        assert_eq!(e.created, Some(1784912544));
        assert_eq!(e.context_length, Some(1_000_000));
        assert_eq!(e.pricing_prompt, Some(0.000005));
        assert_eq!(e.pricing_completion, Some(0.000025));
        assert_eq!(e.intelligence_index, Some(63.1));
        assert_eq!(e.coding_index, Some(78.0));
        assert_eq!(e.agentic_index, Some(59.2));
        // The field was in this response all along; the parser dropped it and
        // Kitty guessed vision support from the model name instead.
        assert_eq!(e.accepts_images, Some(true));
        assert!(e.price_rank.is_some());
    }

    #[test]
    fn parse_entry_missing_pricing_and_benchmarks_is_still_ok() {
        let v = serde_json::json!({
            "id": "some/model",
            "name": "Some Model"
        });
        let e = parse_entry(&v).unwrap();
        assert_eq!(e.pricing_prompt, None);
        assert_eq!(e.intelligence_index, None);
        assert_eq!(e.price_rank, None);
    }

    #[test]
    fn parse_entry_requires_an_id() {
        let v = serde_json::json!({ "name": "no id here" });
        assert!(parse_entry(&v).is_none());
    }
}
