//! `lean_web_search` / `lean_web_search_read_chunk` — Rust port of
//! `kitty_docs_web.py`'s count-tiered Brave/DuckDuckGo search.
//!
//! Tool names and response shapes are kept identical to the Python original:
//! adaptive-pathway keys learned routing preferences on the literal tool-name
//! string, and the model's prompt-visible contract is the JSON envelope, so
//! both are load-bearing (see `docs/PLUGINS.md`).
//!
//! Engines:
//! - **Brave**, with the user's key.
//! - **Firecrawl** (`firecrawl.rs`), key-free by default (at most 5 results a
//!   call, capped per address per day) or with the user's key.
//! - **Wikipedia** (`wikipedia.rs`), beside Firecrawl for reference
//!   questions; not asked for a date-filtered search.
//! - **DuckDuckGo and Bing**, scraped, as the last resort: only when neither
//!   Brave nor Firecrawl produced anything. Unkeyed scraping is what search
//!   used to rest on, and from a throttled address it fails quietly:
//!   DuckDuckGo challenges every request and Bing answers with pages that
//!   match one word of the query. Their results, and Wikipedia's, pass
//!   through `relevance.rs`, and an engine that keeps refusing is paused
//!   (`ratelimit::is_paused`).
//!
//! Tiering:
//! - `count <= NORMAL_MAX_COUNT` (5): Brave if configured; otherwise (or on
//!   Brave failure) Firecrawl with Wikipedia. Inline, full detail.
//! - `count <= EXPANDED_MAX_COUNT` (10): Brave AND Firecrawl (with Wikipedia)
//!   queried concurrently regardless of whether Brave succeeds — "expansion"
//!   means broader source coverage, not lexical query variants. Still inline.
//! - `count > EXPANDED_MAX_COUNT`: same fetch, but the full set is offloaded
//!   to disk and a compact keyword index is returned instead.
//!
//! Every mode offloads and returns a `search_id`, so full detail is always one
//! `lean_web_search_read_chunk` call away.
//!
//! The one unavoidable deviation from Python: `ddgs` has no Rust equivalent,
//! so `ddg_query` scrapes DuckDuckGo's own no-JS HTML endpoint directly. That
//! is what `ddgs` does under the hood too, but it means DuckDuckGo markup
//! changes are now this crate's problem — `parse_ddg_html` is deliberately
//! tolerant (see its doc comment) and pinned by fixture tests.
//!
//! Bing is scraped the same way and for a specific reason: DuckDuckGo answers
//! an unauthenticated scrape with a **bot challenge** under load, and did so
//! for every request in a six-way parallel test. One scraped engine is not a
//! dependable key-free tier, so there are two, queried together, plus
//! `ratelimit`'s process-wide pacing to keep parallel specialists from
//! provoking the challenge in the first place.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::envelope::{error_response, success_response};

pub const NORMAL_MAX_COUNT: usize = 5;
pub const EXPANDED_MAX_COUNT: usize = 10;
pub const MAX_COUNT: usize = 50;
pub const KEYWORDS_PER_ITEM: usize = 5;
pub const MANIFEST_TITLE_MAX_CHARS: usize = 60;
pub const INLINE_SNIPPET_MAX_CHARS: usize = 320;
pub const INLINE_RESPONSE_MAX_CHARS: usize = 8000;
pub const READ_CHUNK_MAX_CHARS: usize = 20000;
/// How many stored searches are retained.
///
/// Was 20, sized for one agent asking one question at a time. A fan-out runs
/// many delegates through this one process at once and each may search
/// repeatedly, so 20 is reached within a single parent turn — and the file a
/// delegate is about to read is exactly the kind that gets evicted. These are
/// small JSON blobs; the cap exists to stop unbounded growth, not to be tight.
pub const MAX_OFFLOAD_FILES: usize = 100;

/// How recently a stored search must have been written to be safe from
/// pruning, regardless of the count cap.
///
/// The count cap alone cannot tell "old" from "in flight". Every search hands
/// the model a `search_id` and invites a later `lean_web_search_read_chunk`
/// call against it, so a concurrent delegate's search can delete a handle
/// another delegate is still holding — which surfaces as `SEARCH_ID_NOT_FOUND`
/// on an id the model was given moments earlier. Age is the discriminator the
/// count cannot supply.
pub const OFFLOAD_GRACE: Duration = Duration::from_secs(15 * 60);
pub const MAX_RATE_LIMIT_RETRIES: u32 = 2;
pub const BASE_BACKOFF_SECONDS: f64 = 1.5;
/// Ceiling on a server-supplied `Retry-After`. The header is a number chosen
/// by the remote side, and honouring it unbounded means one response can park
/// a tool call — and the model's turn behind it — for as long as it likes.
pub const MAX_RETRY_AFTER_SECONDS: f64 = 30.0;
/// `lean_web_search_read_chunk` returns at most this many ids per call.
pub const READ_CHUNK_MAX_IDS: usize = 5;

const BRAVE_ENDPOINT: &str = "https://api.search.brave.com/res/v1/llm/context";
/// DuckDuckGo's no-JS HTML endpoint — the same one `ddgs` drives.
const DDG_ENDPOINT: &str = "https://html.duckduckgo.com/html/";
/// Bing's ordinary results page. Scraped, not an API: Microsoft retired the
/// standalone Bing Search API, so there is no keyed alternative to fall back
/// to for this engine.
const BING_ENDPOINT: &str = "https://www.bing.com/search";

/// One search result, in the shape the Python dicts used. `snippet_full` is
/// offload-only and is never serialized inline (see `inline_view`).
#[derive(Debug, Clone, PartialEq)]
pub struct SearchItem {
    pub id: usize,
    pub title: String,
    pub domain: String,
    pub url: String,
    pub date: Option<String>,
    pub snippet: String,
    pub snippet_full: String,
    pub engine: String,
}

impl SearchItem {
    /// Inline projection: drops `snippet_full` so the uncapped text can never
    /// leak into an inline response by omission (Python's `_inline_view`).
    fn to_inline_json(&self) -> Value {
        // No `domain` (the URL holds it), no `engine` (counted once in
        // `metadata.results_by_engine`) and no empty `date`: every result
        // repeated them, and the model has no use for them.
        let mut m = Map::new();
        m.insert("title".into(), json!(self.title));
        m.insert("url".into(), json!(self.url));
        if let Some(d) = self.date.as_deref().filter(|d| !d.trim().is_empty()) {
            m.insert("date".into(), json!(d));
        }
        m.insert("snippet".into(), json!(self.snippet));
        m.insert("id".into(), json!(self.id));
        Value::Object(m)
    }

    /// Offload projection: everything, including `snippet_full`.
    fn to_stored_json(&self) -> Value {
        let mut m = Map::new();
        m.insert("title".into(), json!(self.title));
        m.insert("domain".into(), json!(self.domain));
        m.insert("url".into(), json!(self.url));
        m.insert("date".into(), json!(self.date));
        m.insert("snippet".into(), json!(self.snippet));
        m.insert("snippet_full".into(), json!(self.snippet_full));
        m.insert("engine".into(), json!(self.engine));
        m.insert("id".into(), json!(self.id));
        Value::Object(m)
    }

    fn from_stored_json(v: &Value) -> Option<Self> {
        Some(Self {
            id: v.get("id")?.as_u64()? as usize,
            title: v
                .get("title")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            domain: v
                .get("domain")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            url: v
                .get("url")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            date: v
                .get("date")
                .and_then(|x| x.as_str())
                .map(|s| s.to_string()),
            snippet: v
                .get("snippet")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            snippet_full: v
                .get("snippet_full")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            engine: v
                .get("engine")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
        })
    }
}

/// Why a Brave call failed. `InvalidQuery` (HTTP 400/422) is a *caller* error
/// and must never trigger a DuckDuckGo fallback — it propagates to the tool
/// boundary as `INVALID_QUERY`. Every other kind is an availability failure
/// and is swallowed into a fallback attempt.
#[derive(Debug, Clone, PartialEq)]
pub enum BraveFailure {
    RateLimitExhausted(String),
    Auth(String),
    Network(String),
    Api(String),
    InvalidQuery(String),
}

impl BraveFailure {
    /// The short string recorded in the response's `metadata.engines` map.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::RateLimitExhausted(_) => "rate_limit_exhausted",
            Self::Auth(_) => "auth",
            Self::Network(_) => "network",
            Self::Api(_) => "api",
            Self::InvalidQuery(_) => "invalid_query",
        }
    }

    pub fn detail(&self) -> &str {
        match self {
            Self::RateLimitExhausted(d)
            | Self::Auth(d)
            | Self::Network(d)
            | Self::Api(d)
            | Self::InvalidQuery(d) => d,
        }
    }
}

/// Why a scraped engine (DuckDuckGo, Bing) failed.
///
/// `Blocked` is the one that matters. An unauthenticated scrape gets refused
/// by a bot challenge, not by an error status — DuckDuckGo serves its
/// challenge page with **HTTP 202**, which `is_success()` happily accepts.
/// Parsing that page finds no results and looks exactly like a query that
/// genuinely matched nothing, so before this existed the tool reported
/// `NO_RESULTS` and told the model to try a broader query. The model then
/// reworded and retried, which raised the request rate, which raised the
/// challenge rate. Distinguishing "refused" from "matched nothing" is what
/// stops that loop.
#[derive(Debug, Clone, PartialEq)]
pub enum ScrapeFailure {
    /// A bot challenge, an anomaly page, or a rate-limit refusal.
    Blocked(String),
    Network(String),
    Http(u16),
}

impl ScrapeFailure {
    /// The short string recorded in the response's `metadata.engines` map,
    /// matching `BraveFailure::kind`'s vocabulary so the map stays uniform.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Blocked(_) => "blocked",
            Self::Network(_) => "network",
            Self::Http(_) => "http_error",
        }
    }

    pub fn detail(&self) -> String {
        match self {
            Self::Blocked(d) | Self::Network(d) => d.clone(),
            Self::Http(code) => format!("HTTP {code}"),
        }
    }
}

// ---------------------------------------------------------------------------
// Pure helpers (all hermetically testable — no network, no clock, no disk)
// ---------------------------------------------------------------------------

const TRACKING_PARAM_PREFIXES: [&str; 1] = ["utm_"];
const TRACKING_PARAM_EXACT: [&str; 7] = [
    "fbclid", "gclid", "msclkid", "mc_cid", "mc_eid", "ref_src", "igshid",
];

/// Removes known tracking/analytics query params while preserving any
/// parameter that's part of the actual resource address (YouTube's `v=`, a
/// wiki's `?id=`, a forum's `?p=`).
///
/// Deliberately an allowlist-of-junk, not a blanket `?.*$` strip: for any URL
/// where the query string *is* the resource, a blanket strip produces a URL
/// that 404s, and a model that then hands it to `lean_web_scrape` gets a
/// broken-link error it can't explain.
pub fn strip_tracking_params(raw: &str) -> String {
    if raw.is_empty() || !raw.contains('?') {
        return raw.to_string();
    }
    let Ok(mut parsed) = url::Url::parse(raw) else {
        return raw.to_string();
    };
    let kept: Vec<(String, String)> = parsed
        .query_pairs()
        .filter(|(k, _)| {
            let lower = k.to_lowercase();
            !(TRACKING_PARAM_PREFIXES.iter().any(|p| lower.starts_with(p))
                || TRACKING_PARAM_EXACT.contains(&lower.as_str()))
        })
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();

    // Python's `urlencode([])` yields "" and `urlunparse` then emits the URL
    // with the trailing "?" gone entirely; matching that means clearing the
    // query rather than setting it to an empty string.
    let serialized = form_urlencoded_serialize(&kept);
    if serialized.is_empty() {
        parsed.set_query(None);
    } else {
        parsed.set_query(Some(&serialized));
    }
    parsed.to_string()
}

fn form_urlencoded_serialize(pairs: &[(String, String)]) -> String {
    let mut out = String::new();
    for (i, (k, v)) in pairs.iter().enumerate() {
        if i > 0 {
            out.push('&');
        }
        out.push_str(&percent_encode_component(k));
        out.push('=');
        out.push_str(&percent_encode_component(v));
    }
    out
}

/// Matches Python `urlencode`'s default `quote_plus` behavior closely enough
/// for the round-trip these URLs take (they're only ever re-parsed by a
/// browser or `lean_web_scrape`, never byte-compared).
fn percent_encode_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Lowercased, tracking-stripped URL used only for cross-engine dedup
/// matching — never shown to the caller.
pub fn normalize_url_key(url: &str) -> String {
    let mut cleaned = strip_tracking_params(url).to_lowercase();
    for prefix in ["https://", "http://"] {
        if let Some(rest) = cleaned.strip_prefix(prefix) {
            cleaned = rest.to_string();
            break;
        }
    }
    if let Some(rest) = cleaned.strip_prefix("www.") {
        cleaned = rest.to_string();
    }
    cleaned.trim_end_matches('/').to_string()
}

/// Strips conversational fluff and clamps length before hitting an API.
pub fn apply_query_guardrails(query: &str) -> String {
    let q = query.trim().trim_matches(['"', '\'']).to_string();
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(
            r"(?i)^(please\s+)?(search\s+for|find\s+me|look\s+up|what\s+is|who\s+is|where\s+is|can\s+you\s+search\s+for)\s+",
        )
        .expect("static regex is valid")
    });
    let q = re.replace(&q, "").trim().to_string();
    let words: Vec<&str> = q.split_whitespace().collect();
    let q = if words.len() > 50 {
        words[..50].join(" ")
    } else {
        q
    };
    // Python slices by *character*, not byte — `q[:400]` on a str with
    // multi-byte chars would panic here if done with byte indexing.
    q.chars().take(400).collect()
}

/// Returns `(snippet, snippet_full)`. `short` is the inline-appropriate text
/// (Brave's own `sources[].snippet`); `full` is the uncapped page extract.
/// When `short` is empty — about 1 in 9 Brave sources, measured live — fall
/// back to a truncated `full` rather than shipping an empty inline snippet.
pub fn split_snippet(short: &str, full: &str) -> (String, String) {
    let full = full.trim().to_string();
    let short = short.trim();
    let short = if short.is_empty() {
        full.as_str()
    } else {
        short
    };
    (
        short.chars().take(INLINE_SNIPPET_MAX_CHARS).collect(),
        full.clone(),
    )
}

/// A source's `age` is a list of the same date in several renderings — e.g.
/// `["Saturday, February 22, 2025", "2025-02-22", "526 days ago", ...]`.
/// Prefer the ISO one; fall back to the first entry.
fn source_date(source: &Value) -> Option<String> {
    let age = source.get("age")?;
    if let Some(s) = age.as_str() {
        return if s.is_empty() {
            None
        } else {
            Some(s.to_string())
        };
    }
    let arr = age.as_array()?;
    let candidates: Vec<&str> = arr
        .iter()
        .filter_map(|a| a.as_str())
        .filter(|s| !s.is_empty())
        .collect();
    static ISO: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let iso = ISO
        .get_or_init(|| regex::Regex::new(r"^\d{4}-\d{2}-\d{2}").expect("static regex is valid"));
    candidates
        .iter()
        .find(|c| iso.is_match(c))
        .or_else(|| candidates.first())
        .map(|s| s.to_string())
}

/// Brave's `sources` is a **dict keyed by URL** — `{url: {title, hostname,
/// age, snippet}}` — not a list of `{"url": ...}` objects. The list shape is
/// still accepted because it's what the API docs described and what a future
/// revision could go back to; anything else yields an empty map rather than
/// failing, since sources are only ever supplementary to `grounding`.
fn normalize_sources(raw: Option<&Value>) -> HashMap<String, Value> {
    let Some(raw) = raw else {
        return HashMap::new();
    };
    if let Some(obj) = raw.as_object() {
        return obj
            .iter()
            .filter(|(_, v)| v.is_object())
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
    }
    if let Some(arr) = raw.as_array() {
        return arr
            .iter()
            .filter(|v| v.is_object())
            .map(|v| {
                (
                    v.get("url")
                        .and_then(|u| u.as_str())
                        .unwrap_or("")
                        .to_string(),
                    v.clone(),
                )
            })
            .collect();
    }
    HashMap::new()
}

pub fn domain_of(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_string()))
        .unwrap_or_default()
}

/// Extracts a flat result list from Brave's grounding/sources response shape.
///
/// Kept infallible: an unexpected shape yields fewer (or zero) items rather
/// than an error. The Python version wrapped this in `_BraveFailure("api",
/// ...)` specifically so a Brave shape change would degrade to DuckDuckGo
/// instead of taking web search down — here that's achieved more directly by
/// never failing at all, with the empty-result case flowing into the same
/// `ALL_ENGINES_FAILED`/`NO_RESULTS` discrimination at the tool boundary.
pub fn parse_brave_results(payload: &Value) -> Vec<SearchItem> {
    let grounding = payload
        .get("grounding")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let sources = normalize_sources(payload.get("sources"));
    let mut items = Vec::new();

    let clean = |raw_url: &str| -> (String, String) {
        let clean_url = strip_tracking_params(raw_url);
        let domain = domain_of(&clean_url);
        (clean_url, domain)
    };

    if let Some(generic) = grounding.get("generic").and_then(|g| g.as_array()) {
        for entry in generic {
            let raw_url = entry.get("url").and_then(|u| u.as_str()).unwrap_or("");
            let (clean_url, domain) = clean(raw_url);
            let empty = json!({});
            let source = sources.get(raw_url).unwrap_or(&empty);

            let snippets: Vec<String> = match entry.get("snippets").and_then(|s| s.as_array()) {
                Some(arr) => arr
                    .iter()
                    .filter_map(|s| s.as_str())
                    .map(String::from)
                    .collect(),
                None => entry
                    .get("snippet")
                    .and_then(|s| s.as_str())
                    .map(|s| vec![s.to_string()])
                    .unwrap_or_default(),
            };
            let joined = snippets.join(" ").trim().to_string();
            let (snippet, snippet_full) = split_snippet(
                source.get("snippet").and_then(|s| s.as_str()).unwrap_or(""),
                &joined,
            );

            items.push(SearchItem {
                id: 0,
                title: entry
                    .get("title")
                    .and_then(|t| t.as_str())
                    .unwrap_or("")
                    .to_string(),
                domain: if domain.is_empty() {
                    source
                        .get("hostname")
                        .and_then(|h| h.as_str())
                        .unwrap_or("")
                        .to_string()
                } else {
                    domain
                },
                url: clean_url,
                date: source_date(entry).or_else(|| source_date(source)),
                snippet,
                snippet_full,
                engine: "brave".to_string(),
            });
        }
    }

    if let Some(poi) = grounding.get("poi").filter(|p| !p.is_null()) {
        let raw_url = poi.get("url").and_then(|u| u.as_str()).unwrap_or("");
        let (clean_url, domain) = clean(raw_url);
        let desc = poi
            .get("description")
            .and_then(|d| d.as_str())
            .unwrap_or("");
        let (snippet, snippet_full) = split_snippet(desc, desc);
        items.push(SearchItem {
            id: 0,
            title: poi
                .get("title")
                .and_then(|t| t.as_str())
                .unwrap_or("")
                .to_string(),
            domain,
            url: clean_url,
            date: None,
            snippet,
            snippet_full,
            engine: "brave".to_string(),
        });
    }

    if let Some(map_entries) = grounding.get("map").and_then(|m| m.as_array()) {
        for entry in map_entries {
            let raw_url = entry.get("url").and_then(|u| u.as_str()).unwrap_or("");
            let (clean_url, domain) = clean(raw_url);
            let desc = entry
                .get("description")
                .and_then(|d| d.as_str())
                .unwrap_or("");
            let (snippet, snippet_full) = split_snippet(desc, desc);
            items.push(SearchItem {
                id: 0,
                title: entry
                    .get("title")
                    .and_then(|t| t.as_str())
                    .unwrap_or("")
                    .to_string(),
                domain,
                url: clean_url,
                date: None,
                snippet,
                snippet_full,
                engine: "brave".to_string(),
            });
        }
    }

    items
}

/// Unwraps DuckDuckGo's `/l/?uddg=<percent-encoded target>` redirect wrapper.
/// Returns the input unchanged when it isn't a wrapper, so both the wrapped
/// and (occasionally served) direct-href shapes work.
fn unwrap_ddg_redirect(href: &str) -> String {
    // Protocol-relative (`//duckduckgo.com/l/?...`) is the common shape;
    // `url::Url::parse` needs an absolute URL, so normalize first.
    let absolute = if let Some(rest) = href.strip_prefix("//") {
        format!("https://{rest}")
    } else {
        href.to_string()
    };
    let Ok(parsed) = url::Url::parse(&absolute) else {
        return href.to_string();
    };
    if let Some((_, target)) = parsed.query_pairs().find(|(k, _)| k == "uddg") {
        return target.into_owned();
    }
    absolute
}

/// Parses DuckDuckGo's no-JS HTML result page.
///
/// Deliberately tolerant: it selects on the long-stable `.result__a` /
/// `.result__snippet` class names and skips any result it can't get a usable
/// URL out of, rather than failing the whole parse. A DuckDuckGo markup
/// change should degrade to "fewer/no DuckDuckGo results" (which the caller
/// already handles — Brave still answers, and `ALL_ENGINES_FAILED` covers the
/// total-failure case), never a hard error. Ad results are excluded by
/// skipping `.result--ad` containers.
pub fn parse_ddg_html(html: &str, count: usize) -> Vec<SearchItem> {
    use scraper::{Html, Selector};

    let document = Html::parse_document(html);
    let (Ok(result_sel), Ok(link_sel), Ok(snippet_sel)) = (
        Selector::parse("div.result, div.web-result"),
        Selector::parse("a.result__a"),
        Selector::parse("a.result__snippet, div.result__snippet"),
    ) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for element in document.select(&result_sel) {
        if out.len() >= count {
            break;
        }
        let classes = element.value().attr("class").unwrap_or("");
        if classes.contains("result--ad") || classes.contains("result--news") {
            continue;
        }

        let Some(link) = element.select(&link_sel).next() else {
            continue;
        };
        let Some(href) = link.value().attr("href") else {
            continue;
        };
        let target = unwrap_ddg_redirect(href);
        if target.is_empty() || !target.starts_with("http") {
            continue;
        }

        let title = link.text().collect::<String>().trim().to_string();
        let body = element
            .select(&snippet_sel)
            .next()
            .map(|s| s.text().collect::<String>().trim().to_string())
            .unwrap_or_default();

        let clean_url = strip_tracking_params(&target);
        let (snippet, snippet_full) = split_snippet(&body, &body);
        out.push(SearchItem {
            id: 0,
            title,
            domain: domain_of(&clean_url),
            url: clean_url,
            date: None,
            snippet,
            snippet_full,
            engine: "duckduckgo".to_string(),
        });
    }
    out
}

/// Markers unique to DuckDuckGo's bot-challenge / anomaly page.
///
/// Only ever consulted for a response that parsed to **zero** results (see
/// `ddg_query`). That ordering is the safety property: a page we successfully
/// pulled results out of is a real results page whatever strings it happens to
/// contain, so this can never demote a working search to a failure.
pub fn ddg_challenge_marker(html: &str) -> bool {
    html.contains("anomaly.js") || html.contains("cc=botnet") || html.contains("challenge-form")
}

/// Unwraps Bing's `bing.com/ck/a?…&u=a1<base64url>` click-tracking wrapper.
///
/// Returns the input unchanged when it isn't a wrapper or the payload won't
/// decode — a tracking URL that still resolves beats dropping the result.
fn unwrap_bing_redirect(href: &str) -> String {
    use base64::Engine as _;

    let Ok(parsed) = url::Url::parse(href) else {
        return href.to_string();
    };
    let Some((_, encoded)) = parsed.query_pairs().find(|(k, _)| k == "u") else {
        return href.to_string();
    };
    // The payload carries a one-byte format tag; `a1` is base64url. Anything
    // else is a shape we don't know how to read.
    let Some(payload) = encoded.strip_prefix("a1") else {
        return href.to_string();
    };
    match base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload) {
        Ok(bytes) => String::from_utf8(bytes).unwrap_or_else(|_| href.to_string()),
        Err(_) => href.to_string(),
    }
}

/// Parses Bing's results page.
///
/// Same deliberate tolerance as `parse_ddg_html`: selects on the long-stable
/// `.b_algo` / `.b_caption` class names and skips any result it can't get a
/// usable URL out of, so a Bing markup change degrades to "fewer/no Bing
/// results" rather than a hard error. Ad containers (`b_ad`) are skipped.
pub fn parse_bing_html(html: &str, count: usize) -> Vec<SearchItem> {
    use scraper::{Html, Selector};

    let document = Html::parse_document(html);
    let (Ok(result_sel), Ok(link_sel), Ok(snippet_sel), Ok(cite_sel)) = (
        Selector::parse("li.b_algo"),
        Selector::parse("h2 a"),
        Selector::parse(".b_caption p, p.b_lineclamp2, div.b_lineclamp2"),
        Selector::parse("cite"),
    ) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for element in document.select(&result_sel) {
        if out.len() >= count {
            break;
        }
        if element.value().attr("class").unwrap_or("").contains("b_ad") {
            continue;
        }

        let Some(link) = element.select(&link_sel).next() else {
            continue;
        };
        let Some(href) = link.value().attr("href") else {
            continue;
        };
        let target = unwrap_bing_redirect(href);
        if !target.starts_with("http") {
            continue;
        }

        let title = link.text().collect::<String>().trim().to_string();
        let body = element
            .select(&snippet_sel)
            .next()
            .map(|s| s.text().collect::<String>().trim().to_string())
            .unwrap_or_default();

        let clean_url = strip_tracking_params(&target);
        // `domain_of` reads the real URL; the visible `<cite>` is only a
        // fallback for a wrapper we failed to unwrap.
        let mut domain = domain_of(&clean_url);
        // `domain_of` keeps the host verbatim, so an undecoded wrapper shows
        // up as `www.bing.com` rather than `bing.com`.
        if domain.is_empty() || domain == "bing.com" || domain.ends_with(".bing.com") {
            if let Some(cite) = element.select(&cite_sel).next() {
                let text = cite.text().collect::<String>();
                let shown = text.split_whitespace().next().unwrap_or("").to_string();
                if !shown.is_empty() {
                    domain = domain_of(&shown);
                }
            }
        }

        let (snippet, snippet_full) = split_snippet(&body, &body);
        out.push(SearchItem {
            id: 0,
            title,
            domain,
            url: clean_url,
            date: None,
            snippet,
            snippet_full,
            engine: "bing".to_string(),
        });
    }
    out
}

/// ~150 common English stopwords, filtered out before frequency-counting a
/// result's title+snippet. Frequency-based (TF), not LSA: at this scale (a
/// handful of short blurbs) there isn't enough text for SVD to find real
/// latent structure beyond what plain term frequency already shows.
const STOPWORDS: &str = "
    a about above after again against all am an and any are aren't as at be because been
    before being below between both but by can't cannot could couldn't did didn't do does
    doesn't doing don't down during each few for from further had hadn't has hasn't have
    haven't having he he'd he'll he's her here here's hers herself him himself his how
    how's i i'd i'll i'm i've if in into is isn't it it's its itself let's me more most
    mustn't my myself no nor not of off on once only or other ought our ours ourselves out
    over own same shan't she she'd she'll she's should shouldn't so some such than that
    that's the their theirs them themselves then there there's these they they'd they'll
    they're they've this those through to too under until up very was wasn't we we'd we'll
    we're we've were weren't what what's when when's where where's which while who who's
    whom why why's will with won't would wouldn't you you'd you'll you're you've your
    yours yourself yourselves new using use used via also into
";

fn stopwords() -> &'static HashSet<&'static str> {
    use std::sync::OnceLock;
    static SET: OnceLock<HashSet<&'static str>> = OnceLock::new();
    SET.get_or_init(|| STOPWORDS.split_whitespace().collect())
}

/// Whether `word` (lowercase) is one of the keyword index's stopwords.
pub fn is_stopword(word: &str) -> bool {
    stopwords().contains(word)
}

/// Deterministic, frequency-based keyword extraction.
///
/// Ordering must be reproducible: Python's `Counter` preserves
/// first-insertion order and its sort is stable, so sorting only by `-count`
/// keeps first-appearance order as the tie-break. Rust's `HashMap` has no
/// such guarantee, so first-appearance index is tracked explicitly and used
/// as the tie-break — same output, without depending on map iteration order.
pub fn extract_keywords(text: &str, top_k: usize) -> Vec<String> {
    use std::sync::OnceLock;
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = RE
        .get_or_init(|| regex::Regex::new(r"[a-zA-Z][a-zA-Z\-']+").expect("static regex is valid"));

    let lowered = text.to_lowercase();
    let mut counts: HashMap<String, (usize, usize)> = HashMap::new();
    let mut order = 0usize;
    for m in re.find_iter(&lowered) {
        let w = m.as_str();
        if w.chars().count() <= 2 || stopwords().contains(w) {
            continue;
        }
        let entry = counts.entry(w.to_string()).or_insert_with(|| {
            let seen_at = order;
            order += 1;
            (0, seen_at)
        });
        entry.0 += 1;
    }

    let mut ranked: Vec<(String, usize, usize)> =
        counts.into_iter().map(|(w, (c, i))| (w, c, i)).collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then(a.2.cmp(&b.2)));
    ranked.into_iter().take(top_k).map(|(w, _, _)| w).collect()
}

/// No ranking/scoring across items — order is just merge order (Brave-first,
/// then DuckDuckGo-only). Keywords are mined from `snippet_full`, not the
/// truncated inline `snippet`: the manifest should reflect everything a
/// follow-up `read_chunk` would return, not just the ~320 chars a caller who
/// skips indexing would see.
pub fn build_index(results: &[SearchItem]) -> Value {
    Value::Array(
        results
            .iter()
            .map(|r| {
                let source_text = if r.snippet_full.is_empty() {
                    r.snippet.clone()
                } else {
                    r.snippet_full.clone()
                };
                json!({
                    "id": r.id,
                    "title": r.title.chars().take(MANIFEST_TITLE_MAX_CHARS).collect::<String>(),
                    "domain": r.domain,
                    "keywords": extract_keywords(&format!("{} {}", r.title, source_text), KEYWORDS_PER_ITEM),
                })
            })
            .collect(),
    )
}

fn inline_view(results: &[SearchItem]) -> Value {
    Value::Array(results.iter().map(|r| r.to_inline_json()).collect())
}

/// Merges Brave's results (always first, when configured) with the key-free
/// co-equal engines, deduping on `normalize_url_key`.
///
/// The co-equal lists are **round-robined**, not concatenated. Concatenating
/// would make whichever engine happened to be listed first own the entire head
/// of the result set, and the head is what a `count<=5` search actually
/// returns — so "co-equal" would quietly mean "DuckDuckGo, plus Bing if you
/// scroll". Interleaving keeps both engines represented in the part the model
/// reads. First-seen wins on a duplicate URL, so an engine only ever loses a
/// position it was going to duplicate anyway.
pub fn merge_dedup(brave: Vec<SearchItem>, coequal: Vec<Vec<SearchItem>>) -> Vec<SearchItem> {
    let mut seen: HashSet<String> = brave.iter().map(|r| normalize_url_key(&r.url)).collect();
    let mut merged = brave;

    let mut cursors: Vec<std::vec::IntoIter<SearchItem>> =
        coequal.into_iter().map(|v| v.into_iter()).collect();
    let mut exhausted = false;
    while !exhausted {
        exhausted = true;
        for cursor in &mut cursors {
            let Some(item) = cursor.next() else {
                continue;
            };
            exhausted = false;
            if seen.insert(normalize_url_key(&item.url)) {
                merged.push(item);
            }
        }
    }
    merged
}

/// `"normal" | "expanded" | "expansive"` for a (already clamped) count.
pub fn mode_for_count(count: usize) -> &'static str {
    if count <= NORMAL_MAX_COUNT {
        "normal"
    } else if count <= EXPANDED_MAX_COUNT {
        "expanded"
    } else {
        "expansive"
    }
}

// ---------------------------------------------------------------------------
// Offload store
// ---------------------------------------------------------------------------

/// Sibling to the tool cache dir — see `paths::search_store_dir`, which owns
/// the resolution (and the `KITTY_PLUGIN_HOME` override that makes it
/// writable on Android).
pub use crate::paths::search_store_dir;

fn offload_path(search_id: &str) -> PathBuf {
    search_store_dir().join(format!("search-{search_id}.json"))
}

fn prune_old_offloads_in(dir: &std::path::Path, now: std::time::SystemTime) {
    if !dir.exists() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with("search-"))
        .filter_map(|e| {
            let mtime = e.metadata().ok()?.modified().ok()?;
            Some((mtime, e.path()))
        })
        .collect();
    // Newest first, so `skip(MAX_OFFLOAD_FILES - 1)` below drops the oldest.
    files.sort_by_key(|(mtime, _)| std::cmp::Reverse(*mtime));
    // -1: room for the new file about to be written.
    for (mtime, stale) in files.into_iter().skip(MAX_OFFLOAD_FILES.saturating_sub(1)) {
        // A file whose age cannot be established (unreadable clock, mtime in
        // the future) is kept: deleting a handle still in use is the expensive
        // mistake, keeping one file too long is not.
        let old_enough = now
            .duration_since(mtime)
            .map(|age| age >= OFFLOAD_GRACE)
            .unwrap_or(false);
        if old_enough {
            let _ = std::fs::remove_file(stale);
        }
    }
}

fn new_search_id() -> String {
    use rand::Rng;
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let salt: u16 = rand::thread_rng().gen();
    format!("{millis:x}-{salt:04x}")
}

/// Persists the full result set so `lean_web_search_read_chunk` can serve
/// `snippet_full` later.
///
/// Reports its failures. It used to swallow them — a failed `create_dir_all`
/// returned early and the write was `let _ =` — while the caller went on
/// handing the model a `search_id` regardless. The model then called
/// `read_chunk` with that id and got `SEARCH_ID_NOT_FOUND`, with nothing
/// anywhere to explain why. On Android, where the store directory was
/// unwritable for every search, that was the failure mode *every single time*.
fn write_offload(search_id: &str, query: &str, results: &[SearchItem]) -> Result<(), String> {
    write_offload_to(&search_store_dir(), search_id, query, results)
}

/// Split from `write_offload` purely for testability: the failure path needs
/// a directory that genuinely cannot be created, which is not something to
/// arrange by mutating the process's idea of its own home.
fn write_offload_to(
    dir: &std::path::Path,
    search_id: &str,
    query: &str,
    results: &[SearchItem],
) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("could not create {}: {e}", dir.display()))?;
    // `dir`, not `search_store_dir()`: the split exists so a test can drive
    // this against a directory of its own, and pruning the *real* store from
    // a test run would be both wrong and surprising.
    prune_old_offloads_in(dir, std::time::SystemTime::now());
    let payload = json!({
        "search_id": search_id,
        "query": query,
        "results": results.iter().map(|r| r.to_stored_json()).collect::<Vec<_>>(),
    });
    let path = dir.join(format!("search-{search_id}.json"));
    std::fs::write(&path, serde_json::to_string(&payload).unwrap_or_default())
        .map_err(|e| format!("could not write {}: {e}", path.display()))
}

// ---------------------------------------------------------------------------
// Network calls
// ---------------------------------------------------------------------------

/// The `metadata.engines` map, pre-seeded with every engine.
///
/// Seeding matters for correctness, not tidiness: `web_search` decides between
/// `NO_RESULTS` and `ALL_ENGINES_FAILED` by looking for at least one `"ok"` in
/// this map, so an engine that is missing entirely and one that succeeded must
/// never be indistinguishable.
fn new_diagnostics() -> HashMap<String, String> {
    HashMap::from([
        ("brave".to_string(), "not_configured".to_string()),
        ("firecrawl".to_string(), "not_queried".to_string()),
        ("wikipedia".to_string(), "not_queried".to_string()),
        ("duckduckgo".to_string(), "not_queried".to_string()),
        ("bing".to_string(), "not_queried".to_string()),
    ])
}

/// The status of an engine that answered but whose every result failed the
/// relevance check: it was reached, so the search was performed, but it said
/// nothing worth showing. Told apart from `"ok"` so the response can say so.
pub const OFF_TOPIC: &str = "off_topic";

/// What one search came to, across engines.
#[derive(Debug, Default)]
pub struct SearchOutcome {
    pub results: Vec<SearchItem>,
    /// Each engine's status: `"ok"`, `OFF_TOPIC`, `"not_queried"`, or why it
    /// failed.
    pub engines: HashMap<String, String>,
    /// How many results each engine had dropped as off-topic.
    pub off_topic: std::collections::BTreeMap<String, usize>,
}

impl SearchOutcome {
    fn new() -> Self {
        Self {
            engines: new_diagnostics(),
            ..Self::default()
        }
    }

    /// Records a gated engine's answer: keeps its on-topic results.
    fn gate(&mut self, engine: &str, query: &str, items: Vec<SearchItem>) -> Vec<SearchItem> {
        let answered = !items.is_empty();
        let (kept, dropped) = crate::relevance::filter(query, items);
        if dropped > 0 {
            self.off_topic.insert(engine.to_string(), dropped);
        }
        let status = if answered && kept.is_empty() {
            OFF_TOPIC
        } else {
            "ok"
        };
        self.engines.insert(engine.to_string(), status.to_string());
        kept
    }
}

/// Jittered exponential backoff for retry `attempt` (0-based).
///
/// Returns the delay rather than sleeping: `rand::thread_rng()` is not `Send`,
/// so the RNG must be dropped before any `.await`.
fn backoff_seconds(attempt: u32) -> f64 {
    use rand::Rng;
    BASE_BACKOFF_SECONDS * 2f64.powi(attempt as i32) + rand::thread_rng().gen_range(0.0..0.5)
}

/// The host's Brave key (see `crate::config`); empty when Brave is off.
fn brave_api_key() -> String {
    crate::config::current().brave_api_key.clone()
}

fn http_client() -> Result<&'static reqwest::Client, String> {
    static CLIENT: std::sync::OnceLock<Result<reqwest::Client, String>> =
        std::sync::OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .timeout(Duration::from_secs(12))
                .connect_timeout(Duration::from_secs(5))
                .build()
                .map_err(|e| e.to_string())
        })
        .as_ref()
        .map_err(Clone::clone)
}

/// Calls Brave's LLM-context search API with bounded 429 retry/backoff.
async fn brave_query(
    query: &str,
    count: usize,
    search_lang: &str,
    freshness: Option<&str>,
    country: &str,
) -> Result<Vec<SearchItem>, BraveFailure> {
    let key = brave_api_key();
    let client = http_client().map_err(BraveFailure::Network)?;

    for attempt in 0..=MAX_RATE_LIMIT_RETRIES {
        let mut params: Vec<(&str, String)> = vec![
            ("q", query.to_string()),
            ("count", count.clamp(1, 50).to_string()),
            ("search_lang", search_lang.to_string()),
            ("country", country.to_string()),
        ];
        if let Some(f) = freshness {
            params.push(("freshness", f.to_string()));
        }

        let response = client
            .get(BRAVE_ENDPOINT)
            .query(&params)
            .header("X-Subscription-Token", &key)
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|e| BraveFailure::Network(e.to_string()))?;

        let status = response.status();
        if status.as_u16() == 429 {
            if attempt < MAX_RATE_LIMIT_RETRIES {
                // Clamped, not merely floored at zero. `Retry-After` is a
                // server-supplied number, and an unbounded sleep on it means
                // one header (`Retry-After: 86400`) parks a tool call for a
                // day inside the model's turn.
                let retry_after = response
                    .headers()
                    .get("Retry-After")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.trim().parse::<f64>().ok())
                    .filter(|v| v.is_finite())
                    .map(|v| v.clamp(0.0, MAX_RETRY_AFTER_SECONDS.min(10.0)));
                let delay = retry_after.unwrap_or_else(|| backoff_seconds(attempt));
                tokio::time::sleep(Duration::from_secs_f64(delay)).await;
                continue;
            }
            let body = read_error_body(response).await;
            return Err(BraveFailure::RateLimitExhausted(body));
        }

        let body =
            match crate::scrape::read_body_capped(response, crate::scrape::SCRAPE_MAX_BODY_BYTES)
                .await
            {
                Ok(b) => String::from_utf8_lossy(&b).into_owned(),
                Err(crate::scrape::BodyReadError::TooLarge) => {
                    return Err(BraveFailure::Api(
                        "response body exceeded the download cap".into(),
                    ));
                }
                Err(crate::scrape::BodyReadError::Network(e)) => {
                    return Err(BraveFailure::Network(e.to_string()));
                }
            };
        if status.as_u16() == 401 || status.as_u16() == 403 {
            return Err(BraveFailure::Auth(body));
        }
        if status.as_u16() == 400 || status.as_u16() == 422 {
            // Brave reports a bad subscription token as **422**, not 401, so
            // status alone can't tell "your key is wrong" from "your query is
            // wrong". The difference decides whether search still works:
            // `InvalidQuery` is a caller error that propagates straight to the
            // model instead of falling back, so misfiling an auth failure as
            // one takes the key-free engines out of play entirely and tells
            // the model to reword a query that was never the problem.
            if brave_body_is_auth_failure(&body) {
                return Err(BraveFailure::Auth(body));
            }
            return Err(BraveFailure::InvalidQuery(body));
        }
        if !status.is_success() {
            return Err(BraveFailure::Api(format!("HTTP {status}: {body}")));
        }

        let payload: Value = serde_json::from_str(&body)
            .map_err(|e| BraveFailure::Api(format!("unparseable response: {e}")))?;
        return Ok(parse_brave_results(&payload));
    }

    Err(BraveFailure::RateLimitExhausted("retries exhausted".into()))
}

/// Whether a Brave 400/422 body is really an authentication failure.
///
/// Matches on Brave's own error vocabulary rather than the status code, which
/// it overloads. Conservative by construction: anything unrecognised stays
/// `InvalidQuery`, preserving the existing behaviour for genuinely malformed
/// queries.
fn brave_body_is_auth_failure(body: &str) -> bool {
    let lowered = body.to_ascii_lowercase();
    lowered.contains("subscription_token")
        || lowered.contains("\"component\":\"authentication\"")
        || lowered.contains("subscription token")
}

/// Reads an error/status body (rate-limit, auth, API-error details) with
/// the same hard cap as real payloads — an error response is still a
/// model-influenced byte stream (audit #112). Oversize bodies degrade to a
/// placeholder rather than a failure, since the status code already carries
/// the outcome.
async fn read_error_body(response: reqwest::Response) -> String {
    match crate::scrape::read_body_capped(response, crate::scrape::SCRAPE_MAX_BODY_BYTES).await {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(crate::scrape::BodyReadError::TooLarge) => {
            "[body exceeded the download cap]".to_string()
        }
        Err(crate::scrape::BodyReadError::Network(_)) => String::new(),
    }
}

/// Classifies a scraped engine's status code.
///
/// `Ok(())` only for a literal 200. The whole bug this replaces came from
/// trusting `is_success()`, which also accepts the **202** DuckDuckGo serves
/// its bot challenge with.
fn classify_scrape_status(status: reqwest::StatusCode) -> Result<(), ScrapeFailure> {
    match status.as_u16() {
        200 => Ok(()),
        // 202: DuckDuckGo's anomaly page. 403/429: an outright refusal.
        code @ (202 | 403 | 429) => Err(ScrapeFailure::Blocked(format!(
            "engine refused the request (HTTP {code})"
        ))),
        code => Err(ScrapeFailure::Http(code)),
    }
}

/// Fetches a scraped engine's HTML, after waiting for its pacing slot.
async fn fetch_scraped(
    engine: &str,
    request: reqwest::RequestBuilder,
) -> Result<String, ScrapeFailure> {
    crate::ratelimit::acquire(engine).await.map_err(|_| {
        ScrapeFailure::Blocked(format!(
            "{engine} is locally rate-limited and the queue is longer than this call can wait for"
        ))
    })?;

    let response = request
        .header("User-Agent", crate::scrape::SCRAPE_USER_AGENT)
        .header("Accept", "text/html,application/xhtml+xml")
        .header("Accept-Language", "en-US,en;q=0.9")
        .send()
        .await
        .map_err(|e| ScrapeFailure::Network(e.to_string()))?;

    let status = response.status();
    let body = match crate::scrape::read_body_capped(response, crate::scrape::SCRAPE_MAX_BODY_BYTES)
        .await
    {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(crate::scrape::BodyReadError::TooLarge) => {
            return Err(ScrapeFailure::Network(
                "response body exceeded the download cap".to_string(),
            ));
        }
        Err(crate::scrape::BodyReadError::Network(e)) => {
            return Err(ScrapeFailure::Network(e.to_string()))
        }
    };

    classify_scrape_status(status)?;
    Ok(body)
}

/// Retries an engine call while it comes back `Blocked`, with jittered
/// backoff. Every other failure returns immediately — a network error or an
/// unexpected status won't be fixed by asking again, and the *other* co-equal
/// engine is already answering in parallel.
async fn with_blocked_retry<F, Fut>(mut attempt_fn: F) -> Result<Vec<SearchItem>, ScrapeFailure>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<Vec<SearchItem>, ScrapeFailure>>,
{
    let mut last = ScrapeFailure::Blocked("no attempt was made".to_string());
    for attempt in 0..=MAX_RATE_LIMIT_RETRIES {
        match attempt_fn().await {
            Ok(results) => return Ok(results),
            Err(blocked @ ScrapeFailure::Blocked(_)) => {
                last = blocked;
                if attempt < MAX_RATE_LIMIT_RETRIES {
                    let delay = backoff_seconds(attempt);
                    tokio::time::sleep(Duration::from_secs_f64(delay)).await;
                }
            }
            Err(other) => return Err(other),
        }
    }
    Err(last)
}

/// The language and country a search was asked for, as the caller gave them.
///
/// Kept as given (`None` when not asked) rather than defaulted up front,
/// because the engines default differently: Brave wants both and has always
/// been sent `en`/`US`, while DuckDuckGo searches with no region at all
/// (`wt-wt`) unless asked, and defaulting it to the US would quietly bias
/// every search that never mentioned a country.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Locale<'a> {
    pub lang: Option<&'a str>,
    pub country: Option<&'a str>,
}

impl Locale<'_> {
    /// A two-letter code, lowercased; anything else is ignored rather than
    /// passed through to an engine.
    pub fn code(value: Option<&str>) -> Option<String> {
        value
            .map(str::trim)
            .filter(|v| v.len() == 2 && v.chars().all(|c| c.is_ascii_alphabetic()))
            .map(str::to_ascii_lowercase)
    }

    /// Brave's `search_lang`/`country`, with the defaults it has always had.
    fn brave(&self) -> (String, String) {
        (
            Self::code(self.lang).unwrap_or_else(|| "en".to_string()),
            Self::code(self.country)
                .map(|c| c.to_ascii_uppercase())
                .unwrap_or_else(|| "US".to_string()),
        )
    }

    /// DuckDuckGo's `kl` region, `<country>-<language>` (`de-de`, `us-en`),
    /// or `wt-wt` - no region - when no country was asked for. DuckDuckGo
    /// spells the United Kingdom `uk`.
    fn ddg_region(&self) -> String {
        match Self::code(self.country) {
            Some(country) => {
                let country = if country == "gb" {
                    "uk".to_string()
                } else {
                    country
                };
                let lang = Self::code(self.lang).unwrap_or_else(|| "en".to_string());
                format!("{country}-{lang}")
            }
            None => "wt-wt".to_string(),
        }
    }

    /// Bing's query parameters: `setlang` (always, English unless asked) and
    /// `cc` when a country was asked for.
    fn bing_params(&self) -> Vec<(&'static str, String)> {
        let mut params = vec![(
            "setlang",
            Self::code(self.lang).unwrap_or_else(|| "en".to_string()),
        )];
        if let Some(country) = Self::code(self.country) {
            params.push(("cc", country.to_ascii_uppercase()));
        }
        params
    }
}

async fn ddg_attempt(
    query: &str,
    count: usize,
    locale: Locale<'_>,
) -> Result<Vec<SearchItem>, ScrapeFailure> {
    let client = http_client().map_err(ScrapeFailure::Network)?;
    let region = locale.ddg_region();
    let html = fetch_scraped(
        "duckduckgo",
        client
            .post(DDG_ENDPOINT)
            .form(&[("q", query), ("kl", region.as_str())]),
    )
    .await?;

    let results = parse_ddg_html(&html, count);
    // Marker check only on an empty parse — see `ddg_challenge_marker`. A 200
    // response can still be a challenge page.
    if results.is_empty() && ddg_challenge_marker(&html) {
        return Err(ScrapeFailure::Blocked(
            "DuckDuckGo returned its bot-challenge page".to_string(),
        ));
    }
    Ok(results)
}

/// DuckDuckGo search, paced and retried on a challenge.
pub async fn ddg_query(
    query: &str,
    count: usize,
    locale: Locale<'_>,
) -> Result<Vec<SearchItem>, ScrapeFailure> {
    let capped = count.clamp(1, 20);
    with_blocked_retry(|| ddg_attempt(query, capped, locale)).await
}

/// Markers for Bing's own block page. Same gating rule as DuckDuckGo's: only
/// consulted when the parse produced nothing.
fn bing_challenge_marker(html: &str) -> bool {
    html.contains("unusual traffic") || html.contains("captcha") || html.contains("blockpage")
}

async fn bing_attempt(
    query: &str,
    count: usize,
    locale: Locale<'_>,
) -> Result<Vec<SearchItem>, ScrapeFailure> {
    let client = http_client().map_err(ScrapeFailure::Network)?;
    let html = fetch_scraped(
        "bing",
        client
            .get(BING_ENDPOINT)
            .query(&[("q", query)])
            .query(&locale.bing_params()),
    )
    .await?;

    let results = parse_bing_html(&html, count);
    if results.is_empty() && bing_challenge_marker(&html) {
        return Err(ScrapeFailure::Blocked(
            "Bing returned a block page".to_string(),
        ));
    }
    Ok(results)
}

/// Bing search, paced and retried on a challenge. Co-equal with DuckDuckGo:
/// the two are queried together whenever Brave isn't answering, so one
/// engine's challenge rate stops being the whole tool's failure rate.
pub async fn bing_query(
    query: &str,
    count: usize,
    locale: Locale<'_>,
) -> Result<Vec<SearchItem>, ScrapeFailure> {
    let capped = count.clamp(1, 20);
    with_blocked_retry(|| bing_attempt(query, capped, locale)).await
}

/// Runs both scraped engines concurrently and merges their on-topic results,
/// recording each engine's outcome. An engine the breaker has paused is not
/// asked.
async fn scraped_search(
    query: &str,
    count: usize,
    locale: Locale<'_>,
    outcome: &mut SearchOutcome,
) -> Vec<SearchItem> {
    let ask = |engine: &'static str| !crate::ratelimit::is_paused(engine);
    let (ask_ddg, ask_bing) = (ask("duckduckgo"), ask("bing"));
    let (ddg_outcome, bing_outcome) = tokio::join!(
        async {
            if ask_ddg {
                Some(ddg_query(query, count, locale).await)
            } else {
                None
            }
        },
        async {
            if ask_bing {
                Some(bing_query(query, count, locale).await)
            } else {
                None
            }
        }
    );

    let mut lists = Vec::new();
    for (engine, result) in [("duckduckgo", ddg_outcome), ("bing", bing_outcome)] {
        match result {
            None => {
                outcome.engines.insert(engine.into(), "paused".into());
            }
            Some(Ok(results)) => {
                crate::ratelimit::record_outcome(engine, false);
                lists.push(outcome.gate(engine, query, results));
            }
            Some(Err(e)) => {
                crate::ratelimit::record_outcome(engine, matches!(e, ScrapeFailure::Blocked(_)));
                outcome.engines.insert(engine.into(), e.kind().into());
            }
        }
    }
    merge_dedup(Vec::new(), lists)
}

/// Records Firecrawl's status (and its key's, when a key was set and
/// failed) and returns its results.
fn record_firecrawl(
    result: crate::firecrawl::FirecrawlOutcome,
    outcome: &mut SearchOutcome,
) -> Vec<SearchItem> {
    if let Some(key_failure) = result.key_failure {
        outcome
            .engines
            .insert("firecrawl_key".into(), key_failure.kind().into());
    }
    match result.results {
        Ok(items) => {
            outcome.engines.insert("firecrawl".into(), "ok".into());
            items
        }
        Err(e) => {
            outcome.engines.insert("firecrawl".into(), e.kind().into());
            Vec::new()
        }
    }
}

/// Wikipedia's on-topic results, or none when the search is date-filtered.
async fn wikipedia_search(
    query: &str,
    locale: Locale<'_>,
    freshness: Option<&str>,
) -> Option<Result<Vec<SearchItem>, &'static str>> {
    if freshness.is_some() {
        return None;
    }
    Some(crate::wikipedia::search(query, crate::wikipedia::FETCH, locale).await)
}

fn record_wikipedia(
    query: &str,
    result: Option<Result<Vec<SearchItem>, &'static str>>,
    outcome: &mut SearchOutcome,
) -> Vec<SearchItem> {
    match result {
        None => Vec::new(),
        Some(Ok(items)) => outcome.gate("wikipedia", query, items),
        Some(Err(kind)) => {
            outcome.engines.insert("wikipedia".into(), kind.into());
            Vec::new()
        }
    }
}

/// How many Wikipedia articles a search of `count` shows.
fn wikipedia_slots(count: usize) -> usize {
    if count <= NORMAL_MAX_COUNT {
        1
    } else {
        2
    }
}

/// Puts up to `wikipedia_slots(count)` articles just inside the shown
/// `count`, after the main engine's best results and before the rest, so a
/// reference article is seen without pushing a better result out.
pub fn place_wikipedia(
    primary: Vec<SearchItem>,
    wikipedia: Vec<SearchItem>,
    count: usize,
) -> Vec<SearchItem> {
    let mut seen: HashSet<String> = primary.iter().map(|r| normalize_url_key(&r.url)).collect();
    let articles: Vec<SearchItem> = wikipedia
        .into_iter()
        .filter(|a| seen.insert(normalize_url_key(&a.url)))
        .take(wikipedia_slots(count))
        .collect();
    if primary.is_empty() && !articles.is_empty() {
        return articles;
    }
    let head = if count <= 1 && !primary.is_empty() {
        // When only 1 result was requested, keep the primary #1 result instead
        // of letting Wikipedia replace it completely.
        return primary;
    } else {
        count.saturating_sub(articles.len()).min(primary.len())
    };
    let mut primary = primary;
    let tail = primary.split_off(head);
    primary.extend(articles);
    primary.extend(tail);
    primary
}

/// Overall budget for a single `normal_search` call (below the daemon's 30 s
/// MCP timeout so we always return what arrived rather than timing out blind).
const SEARCH_DEADLINE: Duration = Duration::from_secs(24);

/// The key-free search: Firecrawl with Wikipedia (within `deadline`), and the
/// scraped engines when Firecrawl fails or spends past half the budget.
async fn free_search(
    query: &str,
    count: usize,
    locale: Locale<'_>,
    freshness: Option<&str>,
    outcome: &mut SearchOutcome,
) -> Vec<SearchItem> {
    let deadline = tokio::time::Instant::now() + SEARCH_DEADLINE;
    let fc_budget = SEARCH_DEADLINE / 2;
    let fc_fut = tokio::time::timeout(
        fc_budget,
        crate::firecrawl::search(query, count, locale, freshness),
    );
    let wiki_fut = tokio::time::timeout_at(deadline, wikipedia_search(query, locale, freshness));
    let (fc_res, wiki_res) = tokio::join!(fc_fut, wiki_fut);
    let fc_res = fc_res.unwrap_or_else(|_| crate::firecrawl::FirecrawlOutcome {
        results: Err(crate::firecrawl::FirecrawlFailure::Network(
            "firecrawl search deadline exceeded".into(),
        )),
        key_failure: None,
    });
    let wiki_res = wiki_res.unwrap_or(Some(Err("timeout")));
    let mut primary = record_firecrawl(fc_res, outcome);
    let articles = record_wikipedia(query, wiki_res, outcome);
    if primary.is_empty() && tokio::time::Instant::now() + Duration::from_secs(2) < deadline {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        primary = tokio::time::timeout(remaining, scraped_search(query, count, locale, outcome))
            .await
            .unwrap_or_default();
    }
    place_wikipedia(primary, articles, count)
}

/// `count <= NORMAL_MAX_COUNT`: Brave if configured; the key-free search
/// only when Brave is absent or fails. `InvalidQuery` is a caller error and
/// propagates directly rather than triggering a fallback.
pub(crate) async fn normal_search(
    query: &str,
    count: usize,
    locale: Locale<'_>,
    freshness: Option<&str>,
) -> Result<SearchOutcome, BraveFailure> {
    let mut outcome = SearchOutcome::new();

    if !brave_api_key().is_empty() {
        let (search_lang, country) = locale.brave();
        match brave_query(query, count, &search_lang, freshness, &country).await {
            Ok(results) => {
                outcome.engines.insert("brave".into(), "ok".into());
                outcome.results = results;
                return Ok(outcome);
            }
            Err(e) => {
                if matches!(e, BraveFailure::InvalidQuery(_)) {
                    return Err(e);
                }
                outcome.engines.insert("brave".into(), e.kind().to_string());
            }
        }
    }

    outcome.results = free_search(query, count, locale, freshness, &mut outcome).await;
    Ok(outcome)
}

/// `count > NORMAL_MAX_COUNT`: queries Brave AND Firecrawl (with Wikipedia)
/// concurrently regardless of whether Brave succeeds — this is the
/// "expansion": broader source coverage, not lexical query variants. Brave
/// comes first. The scraped engines are asked only when neither Brave nor
/// Firecrawl produced anything. Brave's `invalid_query` does not abort the
/// others here; it's only recorded in diagnostics.
async fn dual_engine_search(
    query: &str,
    count: usize,
    locale: Locale<'_>,
    freshness: Option<&str>,
) -> SearchOutcome {
    let mut outcome = SearchOutcome::new();

    let key_configured = !brave_api_key().is_empty();
    let (search_lang, country) = locale.brave();
    let brave_fut = async {
        if key_configured {
            Some(brave_query(query, count, &search_lang, freshness, &country).await)
        } else {
            None
        }
    };
    let (brave_outcome, firecrawl, wikipedia) = tokio::join!(
        brave_fut,
        crate::firecrawl::search(query, count, locale, freshness),
        wikipedia_search(query, locale, freshness)
    );

    let brave_results = match brave_outcome {
        Some(Ok(r)) => {
            outcome.engines.insert("brave".into(), "ok".into());
            r
        }
        Some(Err(e)) => {
            outcome.engines.insert("brave".into(), e.kind().into());
            Vec::new()
        }
        None => Vec::new(),
    };
    let firecrawl_results = record_firecrawl(firecrawl, &mut outcome);
    let articles = record_wikipedia(query, wikipedia, &mut outcome);

    let mut primary = merge_dedup(brave_results, vec![firecrawl_results]);
    if primary.is_empty() {
        primary = scraped_search(query, count, locale, &mut outcome).await;
    }
    outcome.results = place_wikipedia(primary, articles, count);
    outcome
}

// ---------------------------------------------------------------------------
// Tool entry points
// ---------------------------------------------------------------------------

pub async fn web_search(
    query: &str,
    count: usize,
    search_lang: Option<&str>,
    freshness: Option<&str>,
    country: Option<&str>,
) -> String {
    let locale = Locale {
        lang: search_lang,
        country,
    };
    let count = count.clamp(1, MAX_COUNT);
    let guarded_q = apply_query_guardrails(query);
    if guarded_q.is_empty() {
        return error_response(
            "EMPTY_QUERY",
            "The search query was empty or contained only whitespace.",
            None,
            None,
        );
    }

    let mode = mode_for_count(count);
    let outcome = if mode == "normal" {
        match normal_search(&guarded_q, count, locale, freshness).await {
            Ok(v) => v,
            Err(e) => {
                // Only reachable for InvalidQuery — every other kind is
                // swallowed into a fallback attempt inside normal_search.
                return error_response(
                    "INVALID_QUERY",
                    "Brave Search API rejected the query parameters.",
                    Some(e.detail()),
                    Some("Simplify the query text or check freshness/country values."),
                );
            }
        }
    } else {
        dual_engine_search(&guarded_q, count, locale, freshness).await
    };
    let SearchOutcome {
        mut results,
        engines: mut diagnostics,
        off_topic,
    } = outcome;

    if results.is_empty() {
        // "Nothing matched", "only junk came back" and "every engine was
        // broken or unreachable" are different problems with different
        // fixes; returning NO_RESULTS for all of them sends the model off
        // rewording a query that was never the issue. `diagnostics` is the
        // discriminator.
        // An empty Wikipedia `"ok"` must not mask total failure of every actual
        // web search engine as `NO_RESULTS`.
        let any_ok = diagnostics
            .iter()
            .any(|(eng, s)| eng != "wikipedia" && s == "ok");
        let any_off_topic = diagnostics.values().any(|s| s == OFF_TOPIC);
        if any_off_topic && !any_ok {
            let detail = serde_json::to_string(&diagnostics).unwrap_or_default();
            return error_response(
                "NO_RELEVANT_RESULTS",
                "The engines that answered returned only off-topic results, which usually \
                 means they are throttling this computer.",
                Some(&detail),
                Some(
                    "Rewording is unlikely to help. Search again later, or tell the user that \
                     adding a Firecrawl or Brave key in Kitty's Settings makes search reliable.",
                ),
            );
        }
        if !any_ok {
            let detail = serde_json::to_string(&diagnostics).unwrap_or_default();
            return error_response(
                "ALL_ENGINES_FAILED",
                "Every search engine failed; no search was actually performed.",
                Some(&detail),
                Some(
                    "A transient outage or rate limit. Retry once; if it persists the query \
                     itself is not the problem.",
                ),
            );
        }
        return error_response(
            "NO_RESULTS",
            "No results found across the configured search engines.",
            None,
            Some("Try a broader or different query, or increase count."),
        );
    }

    // Re-rank the merged pool by relevance when the decision model is on for
    // it — before ids, the offload and `take(count)`, so all three agree.
    // Only reorders; never drops. A failure keeps the merge order.
    if let Some(decider) = crate::decider::Decider::current("search_rerank") {
        let items: Vec<String> = results
            .iter()
            .map(|r| {
                let snippet: String = r.snippet_full.chars().take(300).collect();
                format!("{} ({}): {snippet}", r.title, r.domain)
            })
            .collect();
        let status = match decider.relevance(&guarded_q, &items).await {
            Some(scores) => {
                let order = crate::decider::order_by(&scores);
                let mut slots: Vec<Option<SearchItem>> = results.drain(..).map(Some).collect();
                results = order.into_iter().filter_map(|i| slots[i].take()).collect();
                "ok"
            }
            None => "skipped",
        };
        diagnostics.insert("rerank".into(), status.into());
    }

    // Ids and the offload write happen for every mode, not just "expansive" —
    // full detail is always one read_chunk call away, so a caller never has
    // to guess in advance whether a search is "big enough" to need it.
    for (idx, item) in results.iter_mut().enumerate() {
        item.id = idx + 1;
    }
    let search_id = new_search_id();
    let offload = write_offload(&search_id, &guarded_q, &results);

    // The results are good either way — only the *follow-up* is lost. So keep
    // returning them, but don't advertise a `search_id` that `read_chunk`
    // would only reject: an id the model cannot use is worse than no id,
    // because it invites a second failing call and explains nothing.
    let mut base_metadata = serde_json::Map::new();
    base_metadata.insert("mode".into(), json!(mode));
    base_metadata.insert("engines".into(), json!(diagnostics));
    if !off_topic.is_empty() {
        base_metadata.insert("off_topic_dropped".into(), json!(off_topic));
    }
    base_metadata.insert("query".into(), json!(guarded_q));
    base_metadata.insert("count".into(), json!(count));
    match &offload {
        Ok(()) => {
            base_metadata.insert("search_id".into(), json!(search_id));
        }
        Err(reason) => {
            // stderr, not stdout: stdout is the JSON-RPC transport. The host
            // inherits stderr (desktop) or captures it (in-process), so this
            // reaches the daemon log either way.
            eprintln!("[kitty-web] search offload unavailable: {reason}");
            base_metadata.insert("read_chunk_available".into(), json!(false));
            base_metadata.insert(
                "read_chunk_unavailable_reason".into(),
                json!(format!(
                    "full snippets could not be stored, so lean_web_search_read_chunk \
                     is unavailable for this search: {reason}"
                )),
            );
        }
    }
    let shown: Vec<SearchItem> = results.iter().take(count).cloned().collect();
    // Which engine each shown result came from, once, instead of on every
    // result.
    let mut by_engine: std::collections::BTreeMap<&str, usize> = Default::default();
    for r in &shown {
        *by_engine.entry(r.engine.as_str()).or_default() += 1;
    }
    base_metadata.insert("results_by_engine".into(), json!(by_engine));
    let base_metadata = Value::Object(base_metadata);

    if mode == "normal" || mode == "expanded" {
        let inline_response = success_response(
            inline_view(&shown),
            None,
            false,
            Some(base_metadata.clone()),
        );
        // Brave's grounding snippets can be page-extract-sized even after the
        // per-result cap in `split_snippet` — this is the hard backstop,
        // independent of mode/count, guaranteeing no reply leaves this
        // function over budget.
        if inline_response.chars().count() <= INLINE_RESPONSE_MAX_CHARS {
            return inline_response;
        }
        let mut meta = base_metadata.as_object().cloned().unwrap_or_default();
        meta.insert("total_results_found".into(), json!(results.len()));
        meta.insert("downgraded_to_index".into(), json!(true));
        meta.insert(
            "inline_chars".into(),
            json!(inline_response.chars().count()),
        );
        return success_response(build_index(&shown), None, false, Some(Value::Object(meta)));
    }

    let mut meta = base_metadata.as_object().cloned().unwrap_or_default();
    meta.insert("total_results_found".into(), json!(results.len()));
    success_response(build_index(&shown), None, false, Some(Value::Object(meta)))
}

/// What the chat's recent searches can offer when a page cannot be read.
#[derive(Debug, Default, PartialEq)]
pub struct Leads {
    /// What a search engine returned of this very page.
    pub excerpt: Option<String>,
    /// Title and address of other results: from the search that found the
    /// page, else pages of the same site.
    pub others: Vec<(String, String)>,
}

/// Recent searches looked through for [`leads`], and other results offered.
const LEAD_SEARCHES: usize = 8;
const LEAD_RESULTS: usize = 4;
const LEAD_EXCERPT_CHARS: usize = 1500;

/// See [`Leads`]. `skip` says which addresses are not worth offering.
pub fn leads(url: &str, skip: impl Fn(&str) -> bool) -> Leads {
    leads_in(&search_store_dir(), url, skip)
}

fn leads_in(dir: &std::path::Path, url: &str, skip: impl Fn(&str) -> bool) -> Leads {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Leads::default();
    };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = entries
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("search-"))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    files.sort_by_key(|(mtime, _)| std::cmp::Reverse(*mtime));

    let key = normalize_url_key(url);
    let domain = domain_of(url);
    let mut same_site: Vec<(String, String)> = Vec::new();
    for (_, path) in files.into_iter().take(LEAD_SEARCHES) {
        let Some(stored) = std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        else {
            continue;
        };
        let results: Vec<SearchItem> = stored["results"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(SearchItem::from_stored_json)
            .collect();
        let other = |r: &&SearchItem| normalize_url_key(&r.url) != key && !skip(&r.url);
        let lead = |r: &SearchItem| (r.title.clone(), r.url.clone());
        if let Some(this) = results.iter().find(|r| normalize_url_key(&r.url) == key) {
            let text = match this.snippet_full.is_empty() {
                true => &this.snippet,
                false => &this.snippet_full,
            };
            return Leads {
                excerpt: (!text.trim().is_empty())
                    .then(|| text.chars().take(LEAD_EXCERPT_CHARS).collect()),
                others: results
                    .iter()
                    .filter(other)
                    .take(LEAD_RESULTS)
                    .map(lead)
                    .collect(),
            };
        }
        for r in results.iter().filter(other).filter(|r| r.domain == domain) {
            if same_site.len() < LEAD_RESULTS && !same_site.iter().any(|(_, u)| *u == r.url) {
                same_site.push(lead(r));
            }
        }
    }
    Leads {
        excerpt: None,
        others: same_site,
    }
}

pub fn web_search_read_chunk(search_id: &str, ids: &[i64]) -> String {
    // `:` alongside the traversal characters: on NTFS `id:stream` names an
    // alternate data stream, which reads and writes outside the plain file the
    // path is meant to name. `kitty-tools`' `cache.rs` already rejects it for
    // exactly this reason (audit #126); this guard had not been kept in step.
    if search_id.contains('/')
        || search_id.contains('\\')
        || search_id.contains("..")
        || search_id.contains(':')
    {
        return error_response(
            "SEARCH_ID_NOT_FOUND",
            "Invalid search_id.",
            None,
            Some("Call lean_web_search again."),
        );
    }

    let path = offload_path(search_id);
    if !path.exists() {
        return error_response(
            "SEARCH_ID_NOT_FOUND",
            &format!("No stored search results for search_id '{search_id}'."),
            None,
            Some(
                "This search_id may have expired (older searches are eventually \
                 discarded) or been mistyped; call lean_web_search again.",
            ),
        );
    }

    let stored: Value = match std::fs::read_to_string(&path)
        .map_err(|e| e.to_string())
        .and_then(|s| serde_json::from_str(&s).map_err(|e| e.to_string()))
    {
        Ok(v) => v,
        Err(e) => {
            return error_response(
                "SEARCH_ID_NOT_FOUND",
                &format!("Stored search results are corrupt: {e}"),
                None,
                Some("Call lean_web_search again."),
            );
        }
    };

    let by_id: HashMap<usize, SearchItem> = stored
        .get("results")
        .and_then(|r| r.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(SearchItem::from_stored_json)
                .map(|item| (item.id, item))
                .collect()
        })
        .unwrap_or_default();

    let truncated_ids = ids.len() > READ_CHUNK_MAX_IDS;
    let candidates: Vec<&SearchItem> = ids
        .iter()
        .take(READ_CHUNK_MAX_IDS)
        .filter_map(|i| usize::try_from(*i).ok())
        .filter_map(|i| by_id.get(&i))
        .collect();

    if candidates.is_empty() {
        return error_response(
            "ID_NOT_FOUND",
            "None of the requested ids exist in this search.",
            None,
            Some("Ids come from a lean_web_search response; call it again if unsure."),
        );
    }

    // `snippet_full` is the whole reason this endpoint exists — it becomes
    // each item's `snippet` here, since a caller reading a specific result
    // wants the full text, not the inline-sized preview. Accumulate in id
    // order and stop before READ_CHUNK_MAX_CHARS, measuring the real
    // serialized size rather than estimating: 5 full Brave page extracts can
    // otherwise be a ~40K-char reply on its own.
    let mut matched: Vec<Value> = Vec::new();
    let mut matched_ids: Vec<usize> = Vec::new();
    let mut running_chars = 0usize;
    let mut char_truncated = false;
    for r in candidates {
        let mut item = r.to_inline_json();
        let mut full = if r.snippet_full.is_empty() {
            r.snippet.clone()
        } else {
            r.snippet_full.clone()
        };
        // Always return *something* for the first requested id, but not at
        // any size: the cap used to be skipped entirely while `matched` was
        // empty, so one oversized `snippet_full` came back whole and the
        // documented ceiling meant nothing. Truncate that snippet to the cap
        // instead of exempting it.
        if matched.is_empty() && full.chars().count() > READ_CHUNK_MAX_CHARS {
            full = full.chars().take(READ_CHUNK_MAX_CHARS).collect();
            char_truncated = true;
        }
        if let Some(obj) = item.as_object_mut() {
            obj.insert("snippet".into(), json!(full));
        }
        let item_chars = serde_json::to_string(&item)
            .unwrap_or_default()
            .chars()
            .count();
        if !matched.is_empty() && running_chars + item_chars > READ_CHUNK_MAX_CHARS {
            char_truncated = true;
            break;
        }
        matched_ids.push(r.id);
        matched.push(item);
        running_chars += item_chars;
    }

    let mut meta = Map::new();
    meta.insert("search_id".into(), json!(search_id));
    if truncated_ids {
        meta.insert("ids_truncated_to".into(), json!(READ_CHUNK_MAX_IDS));
    }
    if char_truncated {
        meta.insert("ids_returned".into(), json!(matched_ids));
    }

    success_response(
        Value::Array(matched),
        None,
        char_truncated,
        Some(Value::Object(meta)),
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_page_that_cannot_be_read_leads_to_the_search_that_found_it() {
        let dir = std::env::temp_dir().join(format!("kitty-web-leads-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let item = |id: usize, url: &str, full: &str| super::SearchItem {
            id,
            title: format!("Result {id}"),
            domain: super::domain_of(url),
            url: url.into(),
            date: None,
            snippet: "short".into(),
            snippet_full: full.into(),
            engine: "brave".into(),
        };
        let results = [
            item(1, "https://a.example/one", "what the page says"),
            item(2, "https://b.example/two", ""),
            item(3, "https://c.example/three", ""),
        ];
        super::write_offload_to(&dir, "1", "q", &results).unwrap();

        let skip = |u: &str| u.contains("c.example");
        let found = super::leads_in(&dir, "https://a.example/one?utm_source=x", skip);
        assert_eq!(found.excerpt.as_deref(), Some("what the page says"));
        let two = ("Result 2".to_string(), "https://b.example/two".to_string());
        assert_eq!(found.others, std::slice::from_ref(&two));
        // An address no search returned: the site's own pages, if any.
        let guessed = super::leads_in(&dir, "https://b.example/guess", skip);
        assert_eq!((guessed.excerpt, guessed.others), (None, vec![two]));
        let unknown = super::leads_in(&dir, "https://z.example/", skip);
        assert_eq!(unknown, super::Leads::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    use super::*;

    /// Nothing asked for: Brave keeps its `en`/`US`, DuckDuckGo stays
    /// region-free and Bing stays English with no country.
    #[test]
    fn an_unset_locale_changes_nothing() {
        let locale = Locale::default();
        assert_eq!(locale.brave(), ("en".to_string(), "US".to_string()));
        assert_eq!(locale.ddg_region(), "wt-wt");
        assert_eq!(locale.bing_params(), vec![("setlang", "en".to_string())]);
    }

    /// An asked-for locale reaches the key-free engines in each one's own
    /// spelling.
    #[test]
    fn a_locale_maps_onto_each_engine() {
        let locale = Locale {
            lang: Some("de"),
            country: Some("DE"),
        };
        assert_eq!(locale.brave(), ("de".to_string(), "DE".to_string()));
        assert_eq!(locale.ddg_region(), "de-de");
        assert_eq!(
            locale.bing_params(),
            vec![("setlang", "de".to_string()), ("cc", "DE".to_string())]
        );
        let uk = Locale {
            lang: None,
            country: Some("gb"),
        };
        assert_eq!(uk.ddg_region(), "uk-en", "DuckDuckGo spells it uk");
    }

    /// Anything that is not a two-letter code is dropped, not forwarded.
    #[test]
    fn a_malformed_locale_is_ignored() {
        let locale = Locale {
            lang: Some("english"),
            country: Some("U$"),
        };
        assert_eq!(locale.ddg_region(), "wt-wt");
        assert_eq!(locale.bing_params(), vec![("setlang", "en".to_string())]);
    }

    fn item(url: &str, engine: &str) -> SearchItem {
        SearchItem {
            id: 0,
            title: "t".into(),
            domain: domain_of(url),
            url: url.into(),
            date: None,
            snippet: "s".into(),
            snippet_full: "s".into(),
            engine: engine.into(),
        }
    }

    #[test]
    fn strip_tracking_keeps_resource_params_and_drops_junk() {
        // The exact regression the Python comment calls out: a blanket
        // `?.*$` strip breaks YouTube links.
        let cleaned =
            strip_tracking_params("https://youtube.com/watch?v=abc123&utm_source=x&fbclid=y");
        assert!(cleaned.contains("v=abc123"), "got {cleaned}");
        assert!(!cleaned.contains("utm_source"));
        assert!(!cleaned.contains("fbclid"));
    }

    #[test]
    fn strip_tracking_drops_query_entirely_when_only_junk() {
        let cleaned = strip_tracking_params("https://example.com/page?utm_source=x");
        assert_eq!(cleaned, "https://example.com/page");
    }

    #[test]
    fn strip_tracking_leaves_queryless_urls_untouched() {
        assert_eq!(
            strip_tracking_params("https://example.com/a/b"),
            "https://example.com/a/b"
        );
    }

    #[test]
    fn normalize_url_key_ignores_scheme_www_and_trailing_slash() {
        assert_eq!(
            normalize_url_key("https://www.Example.com/Path/"),
            normalize_url_key("http://example.com/path")
        );
    }

    #[test]
    fn query_guardrails_strip_conversational_prefixes_and_clamp() {
        assert_eq!(
            apply_query_guardrails("  please search for rust wasm  "),
            "rust wasm"
        );
        assert_eq!(
            apply_query_guardrails("\"what is borrow checker\""),
            "borrow checker"
        );
        let long = "word ".repeat(80);
        assert_eq!(apply_query_guardrails(&long).split_whitespace().count(), 50);
    }

    #[test]
    fn query_guardrails_clamp_by_chars_not_bytes() {
        // A byte-index slice here would panic mid-codepoint; Python slices
        // by character, so this must too.
        let q = "\u{4e2d}".repeat(500);
        let out = apply_query_guardrails(&q);
        assert_eq!(out.chars().count(), 400);
    }

    #[test]
    fn split_snippet_falls_back_to_full_when_short_is_empty() {
        let (snippet, full) = split_snippet("", "  the full page extract  ");
        assert_eq!(snippet, "the full page extract");
        assert_eq!(full, "the full page extract");
    }

    #[test]
    fn split_snippet_caps_inline_but_never_full() {
        let long = "x".repeat(1000);
        let (snippet, full) = split_snippet("", &long);
        assert_eq!(snippet.chars().count(), INLINE_SNIPPET_MAX_CHARS);
        assert_eq!(full.chars().count(), 1000);
    }

    #[test]
    fn parse_brave_reads_the_dict_keyed_sources_shape() {
        // Brave's `sources` is a dict keyed by URL, not a list — the exact
        // shape confusion the Python docstring documents.
        let payload = json!({
            "grounding": {
                "generic": [{
                    "url": "https://example.com/a?utm_source=brave",
                    "title": "Example A",
                    "snippets": ["first part", "second part"],
                    "age": ["Saturday, February 22, 2025", "2025-02-22"]
                }]
            },
            "sources": {
                "https://example.com/a?utm_source=brave": {
                    "hostname": "example.com",
                    "snippet": "short blurb"
                }
            }
        });
        let items = parse_brave_results(&payload);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "Example A");
        assert_eq!(items[0].snippet, "short blurb");
        assert_eq!(items[0].snippet_full, "first part second part");
        assert_eq!(items[0].engine, "brave");
        // ISO rendering preferred over the human one.
        assert_eq!(items[0].date.as_deref(), Some("2025-02-22"));
        // Tracking param stripped from the surfaced URL.
        assert_eq!(items[0].url, "https://example.com/a");
    }

    #[test]
    fn parse_brave_accepts_the_legacy_list_sources_shape() {
        let payload = json!({
            "grounding": {"generic": [{"url": "https://e.com/x", "title": "X", "snippet": "s"}]},
            "sources": [{"url": "https://e.com/x", "snippet": "listed"}]
        });
        let items = parse_brave_results(&payload);
        assert_eq!(items[0].snippet, "listed");
    }

    #[test]
    fn parse_brave_tolerates_a_totally_unexpected_shape() {
        // Must degrade to "no results" (which the caller turns into a
        // DuckDuckGo fallback / ALL_ENGINES_FAILED), never panic.
        assert!(parse_brave_results(&json!({"unexpected": true})).is_empty());
        assert!(parse_brave_results(&json!({"grounding": "not-an-object"})).is_empty());
        assert!(parse_brave_results(&json!(null)).is_empty());
    }

    #[test]
    fn parse_brave_includes_poi_and_map_entries() {
        let payload = json!({
            "grounding": {
                "poi": {"url": "https://p.com", "title": "P", "description": "poi desc"},
                "map": [{"url": "https://m.com", "title": "M", "description": "map desc"}]
            }
        });
        let items = parse_brave_results(&payload);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].snippet, "poi desc");
        assert_eq!(items[1].snippet, "map desc");
    }

    const DDG_FIXTURE: &str = r##"
    <html><body>
      <div class="result results_links results_links_deep web-result">
        <h2 class="result__title">
          <a rel="nofollow" class="result__a"
             href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fone%3Fv%3D1&amp;rut=abc">First Result</a>
        </h2>
        <a class="result__snippet" href="#">The first snippet body.</a>
      </div>
      <div class="result results_links result--ad">
        <h2 class="result__title"><a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fad.com">Ad</a></h2>
        <a class="result__snippet">Should be skipped.</a>
      </div>
      <div class="result results_links web-result">
        <h2 class="result__title">
          <a class="result__a" href="https://direct.example.org/two">Second Result</a>
        </h2>
        <a class="result__snippet">Second snippet.</a>
      </div>
    </body></html>
    "##;

    #[test]
    fn parse_ddg_unwraps_redirects_skips_ads_and_handles_direct_hrefs() {
        let items = parse_ddg_html(DDG_FIXTURE, 10);
        assert_eq!(items.len(), 2, "ad result must be skipped");
        assert_eq!(items[0].title, "First Result");
        assert_eq!(items[0].url, "https://example.com/one?v=1");
        assert_eq!(items[0].domain, "example.com");
        assert_eq!(items[0].snippet, "The first snippet body.");
        assert_eq!(items[0].engine, "duckduckgo");
        // Direct (non-wrapped) href shape still works.
        assert_eq!(items[1].url, "https://direct.example.org/two");
    }

    #[test]
    fn parse_ddg_respects_count_and_survives_garbage() {
        assert_eq!(parse_ddg_html(DDG_FIXTURE, 1).len(), 1);
        assert!(parse_ddg_html("<html><body>nothing here</body></html>", 10).is_empty());
        assert!(parse_ddg_html("", 10).is_empty());
        assert!(parse_ddg_html("<<<not really html", 10).is_empty());
    }

    // Mirrors Bing's live markup: `li.b_algo`, a `b_tpcn` breadcrumb block
    // carrying the same wrapped href as the `h2` title link, and the snippet
    // in `.b_caption p.b_lineclamp2`. The `u=a1…` payloads are base64url of
    // the URLs asserted below.
    const BING_FIXTURE: &str = r##"
    <html><body><ol id="b_results">
      <li class="b_algo">
        <div class="b_tpcn"><a class="tilk" href="https://www.bing.com/ck/a?!&amp;&amp;p=1&amp;u=a1aHR0cHM6Ly9leGFtcGxlLmNvbS9vbmU_dj0x&amp;ntb=1">
          <cite>https://example.com <span class="b_ctdif">&#8250; one</span></cite>
        </a></div>
        <h2 class=""><a target="_blank" href="https://www.bing.com/ck/a?!&amp;&amp;p=1&amp;u=a1aHR0cHM6Ly9leGFtcGxlLmNvbS9vbmU_dj0x&amp;ntb=1">First Result</a></h2>
        <div class="b_caption"><p class="b_lineclamp2">The first snippet body.</p></div>
      </li>
      <li class="b_ad b_algo">
        <h2><a href="https://www.bing.com/ck/a?u=a1aHR0cHM6Ly9hZC5jb20&amp;ntb=1">Ad</a></h2>
        <div class="b_caption"><p class="b_lineclamp2">Should be skipped.</p></div>
      </li>
      <li class="b_algo">
        <h2><a href="https://direct.example.org/two">Second Result</a></h2>
        <div class="b_caption"><p class="b_lineclamp2">Second snippet.</p></div>
      </li>
      <li class="b_algo">
        <h2><a href="https://www.bing.com/ck/a?u=zzNOT_BASE64_TAG&amp;ntb=1">Undecodable</a></h2>
      </li>
    </ol></body></html>
    "##;

    #[test]
    fn parse_bing_decodes_redirects_skips_ads_and_handles_direct_hrefs() {
        let items = parse_bing_html(BING_FIXTURE, 10);
        assert_eq!(items.len(), 3, "ad result must be skipped");

        assert_eq!(items[0].title, "First Result");
        assert_eq!(items[0].url, "https://example.com/one?v=1");
        assert_eq!(items[0].domain, "example.com");
        assert_eq!(items[0].snippet, "The first snippet body.");
        assert_eq!(items[0].engine, "bing");

        // Direct (non-wrapped) href shape still works.
        assert_eq!(items[1].url, "https://direct.example.org/two");

        // An unknown payload tag keeps the tracking URL rather than dropping
        // the result — it still resolves. The visible `<cite>` is absent here,
        // so the domain falls back to bing.com; that is the documented cost.
        assert!(items[2].url.starts_with("https://www.bing.com/ck/a"));
    }

    #[test]
    fn parse_bing_falls_back_to_cite_when_the_wrapper_will_not_decode() {
        const FIXTURE: &str = r##"
        <html><body><ol><li class="b_algo">
          <div class="b_tpcn"><a class="tilk"><cite>https://shown.example.net &#8250; path</cite></a></div>
          <h2><a href="https://www.bing.com/ck/a?u=zzbroken&amp;ntb=1">T</a></h2>
        </li></ol></body></html>
        "##;
        let items = parse_bing_html(FIXTURE, 10);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].domain, "shown.example.net");
    }

    #[test]
    fn parse_bing_respects_count_and_survives_garbage() {
        assert_eq!(parse_bing_html(BING_FIXTURE, 1).len(), 1);
        assert!(parse_bing_html("<html><body>nothing here</body></html>", 10).is_empty());
        assert!(parse_bing_html("", 10).is_empty());
        assert!(parse_bing_html("<<<not really html", 10).is_empty());
    }

    #[test]
    fn unwrap_bing_redirect_is_identity_for_non_wrappers() {
        assert_eq!(
            unwrap_bing_redirect("https://plain.example.com/x?a=1"),
            "https://plain.example.com/x?a=1"
        );
        assert_eq!(unwrap_bing_redirect("not a url"), "not a url");
        // A wrapper with no `u` at all.
        assert_eq!(
            unwrap_bing_redirect("https://www.bing.com/ck/a?p=1"),
            "https://www.bing.com/ck/a?p=1"
        );
    }

    /// The exact bytes that made the original bug silent: DuckDuckGo's anomaly
    /// page, which arrives with HTTP 202 and parses to zero results.
    const DDG_CHALLENGE_FIXTURE: &str = r##"
    <html><head><title>DuckDuckGo</title></head><body>
      <div class="anomaly-modal__mask"></div>
      <p>Unfortunately, bots use DuckDuckGo too.</p>
      <form id="challenge-form" action="//duckduckgo.com/anomaly.js?sv=html&cc=botnet&q=python" method="POST"></form>
    </body></html>
    "##;

    #[test]
    fn a_challenge_page_is_recognised_and_a_real_page_is_not() {
        assert!(ddg_challenge_marker(DDG_CHALLENGE_FIXTURE));
        assert!(parse_ddg_html(DDG_CHALLENGE_FIXTURE, 10).is_empty());

        // The real results fixture must never be mistaken for a challenge —
        // this is the assertion that keeps the marker check from demoting a
        // working search to a failure.
        assert!(!ddg_challenge_marker(DDG_FIXTURE));
    }

    #[test]
    fn a_202_is_blocked_not_success() {
        use reqwest::StatusCode;
        // The whole bug: 202 passes `is_success()`.
        assert!(StatusCode::ACCEPTED.is_success());

        assert_eq!(
            classify_scrape_status(StatusCode::ACCEPTED),
            Err(ScrapeFailure::Blocked(
                "engine refused the request (HTTP 202)".to_string()
            ))
        );
        assert_eq!(
            classify_scrape_status(StatusCode::TOO_MANY_REQUESTS).map_err(|e| e.kind()),
            Err("blocked")
        );
        assert_eq!(
            classify_scrape_status(StatusCode::FORBIDDEN).map_err(|e| e.kind()),
            Err("blocked")
        );
        assert_eq!(
            classify_scrape_status(StatusCode::INTERNAL_SERVER_ERROR),
            Err(ScrapeFailure::Http(500))
        );
        assert!(classify_scrape_status(StatusCode::OK).is_ok());
    }

    #[test]
    fn an_invalid_brave_key_is_auth_not_invalid_query() {
        // Verbatim from a live 422 against Brave with a bad key. Filing this
        // as InvalidQuery stops the key-free fallback dead.
        let body = r#"{"error":{"code":"SUBSCRIPTION_TOKEN_INVALID","detail":"The provided subscription token is invalid.","meta":{"component":"authentication"},"status":422},"type":"ErrorResponse"}"#;
        assert!(brave_body_is_auth_failure(body));

        // A genuinely malformed query must still be a caller error.
        assert!(!brave_body_is_auth_failure(
            r#"{"error":{"code":"VALIDATION","detail":"freshness is not a valid value"}}"#
        ));
        assert!(!brave_body_is_auth_failure(""));
    }

    #[test]
    fn diagnostics_name_every_engine_up_front() {
        // `web_search` discriminates NO_RESULTS from ALL_ENGINES_FAILED by
        // looking for an "ok" here, so a missing engine must not read as one
        // that ran.
        let d = new_diagnostics();
        assert_eq!(d.len(), 5);
        for engine in ["brave", "firecrawl", "wikipedia", "duckduckgo", "bing"] {
            assert!(d.contains_key(engine), "{engine} missing from diagnostics");
        }
        assert!(!d.values().any(|v| v == "ok"));
    }

    fn titled(url: &str, title: &str, engine: &str) -> SearchItem {
        SearchItem {
            title: title.to_string(),
            ..item(url, engine)
        }
    }

    #[test]
    fn a_wikipedia_article_goes_last_of_the_shown_results() {
        let primary: Vec<SearchItem> = (1..=5)
            .map(|i| item(&format!("https://example.com/{i}"), "firecrawl"))
            .collect();
        let wiki = vec![
            item("https://en.wikipedia.org/wiki/A", "wikipedia"),
            item("https://en.wikipedia.org/wiki/B", "wikipedia"),
        ];
        let placed = place_wikipedia(primary.clone(), wiki.clone(), 5);
        let engines: Vec<&str> = placed.iter().map(|r| r.engine.as_str()).collect();
        assert_eq!(
            engines,
            [
                "firecrawl",
                "firecrawl",
                "firecrawl",
                "firecrawl",
                "wikipedia",
                "firecrawl"
            ]
        );

        // A wider search shows two.
        let placed = place_wikipedia(primary, wiki.clone(), 10);
        assert_eq!(placed.iter().filter(|r| r.engine == "wikipedia").count(), 2);

        // With nothing else, the articles are the results.
        let placed = place_wikipedia(Vec::new(), wiki, 5);
        assert_eq!(placed.len(), 1);
    }

    #[test]
    fn a_wikipedia_article_the_engine_already_found_is_not_repeated() {
        let primary = vec![item("https://en.wikipedia.org/wiki/A", "firecrawl")];
        let wiki = vec![
            item("https://en.wikipedia.org/wiki/A", "wikipedia"),
            item("https://en.wikipedia.org/wiki/B", "wikipedia"),
        ];
        let placed = place_wikipedia(primary, wiki, 5);
        let urls: Vec<&str> = placed.iter().map(|r| r.url.as_str()).collect();
        assert_eq!(
            urls,
            [
                "https://en.wikipedia.org/wiki/A",
                "https://en.wikipedia.org/wiki/B"
            ]
        );
    }

    #[test]
    fn an_engine_with_only_junk_is_off_topic_not_ok() {
        let mut outcome = SearchOutcome::new();
        let kept = outcome.gate(
            "bing",
            "Hearst TextTiling algorithm",
            vec![
                titled("https://www.hearst.com/", "Home - HEARST", "bing"),
                titled(
                    "https://en.wikipedia.org/wiki/William_Randolph_Hearst",
                    "William Randolph Hearst",
                    "bing",
                ),
            ],
        );
        assert!(kept.is_empty());
        assert_eq!(outcome.engines["bing"], OFF_TOPIC);
        assert_eq!(outcome.off_topic["bing"], 2);

        // An engine that found nothing at all is still "ok": it answered.
        let kept = outcome.gate("duckduckgo", "Hearst TextTiling algorithm", Vec::new());
        assert!(kept.is_empty());
        assert_eq!(outcome.engines["duckduckgo"], "ok");
    }

    /// A fan-out runs many delegates through this one process, each searching
    /// and each holding a `search_id` it intends to read later. The count cap
    /// must not be able to delete a handle that is still in flight.
    #[test]
    fn a_flood_of_searches_cannot_evict_a_handle_still_in_flight() {
        let dir = std::env::temp_dir().join(format!("kw-offload-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let results = vec![item("https://example.com/a", "bing")];
        write_offload_to(&dir, "first", "q", &results).expect("first offload written");

        // Well past the cap, all of them written now.
        for i in 0..(MAX_OFFLOAD_FILES + 20) {
            write_offload_to(&dir, &format!("flood{i}"), "q", &results)
                .expect("flood offload written");
        }

        assert!(
            dir.join("search-first.json").exists(),
            "a handle written moments ago was evicted by concurrent searches"
        );

        // With the grace period elapsed, the cap applies again and the oldest go.
        let later = std::time::SystemTime::now() + OFFLOAD_GRACE + Duration::from_secs(1);
        prune_old_offloads_in(&dir, later);
        let remaining = std::fs::read_dir(&dir).unwrap().count();
        assert!(
            remaining <= MAX_OFFLOAD_FILES,
            "the cap stopped applying entirely: {remaining} files left"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_offload_past_the_grace_period_is_still_pruned() {
        let dir = std::env::temp_dir().join(format!("kw-offload-age-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let results = vec![item("https://example.com/a", "bing")];
        for i in 0..(MAX_OFFLOAD_FILES + 5) {
            write_offload_to(&dir, &format!("s{i}"), "q", &results).unwrap();
        }
        let before = std::fs::read_dir(&dir).unwrap().count();
        assert_eq!(
            before,
            MAX_OFFLOAD_FILES + 5,
            "nothing pruned inside the grace"
        );

        prune_old_offloads_in(
            &dir,
            std::time::SystemTime::now() + OFFLOAD_GRACE + Duration::from_secs(1),
        );
        let after = std::fs::read_dir(&dir).unwrap().count();
        assert!(after < before, "the age floor disabled pruning outright");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_dedup_prefers_brave_and_drops_equivalent_ddg_urls() {
        let brave = vec![item("https://example.com/a", "brave")];
        let ddg = vec![
            item("https://www.example.com/a/", "duckduckgo"),
            item("https://other.com/b", "duckduckgo"),
        ];
        let merged = merge_dedup(brave, vec![ddg]);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].engine, "brave");
        assert_eq!(merged[1].url, "https://other.com/b");
    }

    #[test]
    fn merge_dedup_round_robins_the_coequal_engines() {
        let ddg = vec![
            item("https://d1.com", "duckduckgo"),
            item("https://d2.com", "duckduckgo"),
            item("https://d3.com", "duckduckgo"),
        ];
        let bing = vec![
            item("https://b1.com", "bing"),
            item("https://b2.com", "bing"),
        ];
        let merged = merge_dedup(Vec::new(), vec![ddg, bing]);

        // Bing must reach the head of the list, not trail all of DuckDuckGo:
        // `count<=5` only ever returns the head.
        let engines: Vec<&str> = merged.iter().map(|r| r.engine.as_str()).collect();
        assert_eq!(
            engines,
            ["duckduckgo", "bing", "duckduckgo", "bing", "duckduckgo"]
        );
    }

    #[test]
    fn merge_dedup_drops_cross_engine_duplicates_and_survives_uneven_lists() {
        let ddg = vec![item("https://same.com/x", "duckduckgo")];
        let bing = vec![
            item("https://www.same.com/x/", "bing"),
            item("https://only-bing.com", "bing"),
        ];
        let merged = merge_dedup(Vec::new(), vec![ddg, bing]);
        assert_eq!(merged.len(), 2, "the equivalent URL must collapse");
        assert_eq!(merged[0].engine, "duckduckgo");
        assert_eq!(merged[1].url, "https://only-bing.com");
    }

    #[test]
    fn merge_dedup_handles_empty_and_absent_engines() {
        assert!(merge_dedup(Vec::new(), Vec::new()).is_empty());
        assert!(merge_dedup(Vec::new(), vec![Vec::new(), Vec::new()]).is_empty());
        let only = merge_dedup(
            Vec::new(),
            vec![Vec::new(), vec![item("https://b.com", "bing")]],
        );
        assert_eq!(only.len(), 1);
    }

    #[test]
    fn mode_tiers_match_the_documented_thresholds() {
        assert_eq!(mode_for_count(1), "normal");
        assert_eq!(mode_for_count(5), "normal");
        assert_eq!(mode_for_count(6), "expanded");
        assert_eq!(mode_for_count(10), "expanded");
        assert_eq!(mode_for_count(11), "expansive");
    }

    #[test]
    fn extract_keywords_is_deterministic_and_drops_stopwords() {
        let text = "The quick brown fox and the quick brown dog with the fox";
        let first = extract_keywords(text, 5);
        let second = extract_keywords(text, 5);
        assert_eq!(first, second, "must be reproducible across calls");
        assert!(!first
            .iter()
            .any(|w| w == "the" || w == "and" || w == "with"));
        // "quick"/"brown"/"fox" all appear; counts order them, first-appearance breaks ties.
        assert_eq!(first[0], "quick");
        assert_eq!(first[1], "brown");
        assert_eq!(first[2], "fox");
    }

    #[test]
    fn extract_keywords_skips_short_words() {
        assert!(extract_keywords("go up at ax bee", 5)
            .iter()
            .all(|w| w.len() > 2));
    }

    #[test]
    fn build_index_uses_snippet_full_and_caps_title() {
        let mut r = item("https://e.com", "brave");
        r.id = 1;
        r.title = "T".repeat(200);
        r.snippet = "inline".into();
        r.snippet_full = "distinctive fulltext keyword appears here".into();
        let index = build_index(&[r]);
        let entry = &index[0];
        assert_eq!(
            entry["title"].as_str().unwrap().chars().count(),
            MANIFEST_TITLE_MAX_CHARS
        );
        let kws: Vec<String> = entry["keywords"]
            .as_array()
            .unwrap()
            .iter()
            .map(|k| k.as_str().unwrap().to_string())
            .collect();
        assert!(
            kws.contains(&"distinctive".to_string()),
            "keywords must come from snippet_full: {kws:?}"
        );
    }

    #[test]
    fn inline_view_never_leaks_snippet_full() {
        let mut r = item("https://e.com", "brave");
        r.snippet_full = "SECRET-UNCAPPED-TEXT".into();
        let v = inline_view(&[r]);
        let serialized = serde_json::to_string(&v).unwrap();
        assert!(!serialized.contains("SECRET-UNCAPPED-TEXT"));
        assert!(!serialized.contains("snippet_full"));
    }

    #[test]
    fn read_chunk_rejects_path_traversal_in_search_id() {
        // `x:y` names an NTFS alternate data stream, which reads and writes
        // outside the plain file — `kitty-tools`' cache guard has rejected it
        // since audit #126 and this one had not kept up.
        for bad in ["../etc/passwd", "a/b", "a\\b", "..", "id:stream", "C:x"] {
            let out = web_search_read_chunk(bad, &[1]);
            let v: Value = serde_json::from_str(&out).unwrap();
            assert_eq!(v["error_code"], "SEARCH_ID_NOT_FOUND", "must reject {bad}");
        }
    }

    /// The offload write used to swallow every failure while the caller
    /// handed the model a `search_id` anyway — so `read_chunk` answered
    /// `SEARCH_ID_NOT_FOUND` with nothing anywhere to explain why. On Android,
    /// where the store directory was unwritable for every search, that was the
    /// outcome of *every* search. It must report instead.
    #[test]
    fn an_unwritable_offload_store_is_reported_not_swallowed() {
        // A plain file where the store directory should be: `create_dir_all`
        // cannot succeed against it on any platform, which is the portable way
        // to stand in for Android's unwritable location.
        let blocker = std::env::temp_dir().join(format!(
            "kitty-web-offload-blocker-{}-{}",
            std::process::id(),
            new_search_id()
        ));
        std::fs::write(&blocker, b"not a directory").unwrap();

        let err = write_offload_to(&blocker, "id", "q", &[])
            .expect_err("a file standing in for the store directory must fail the write");
        assert!(
            err.contains(&blocker.display().to_string()),
            "the reason must name the path that could not be used, got: {err}"
        );

        let _ = std::fs::remove_file(&blocker);
    }

    #[test]
    fn read_chunk_reports_missing_search_id_cleanly() {
        let out = web_search_read_chunk("deadbeef-0000", &[1]);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["status"], "error");
        assert_eq!(v["error_code"], "SEARCH_ID_NOT_FOUND");
    }

    #[tokio::test]
    async fn empty_query_is_rejected_before_any_network_call() {
        for q in ["", "   ", "\t\n"] {
            let out = web_search(q, 5, Some("en"), None, Some("US")).await;
            let v: Value = serde_json::from_str(&out).unwrap();
            assert_eq!(v["error_code"], "EMPTY_QUERY");
        }
    }

    /// End-to-end round trip through the real offload store, exercising the
    /// write → read_chunk path (and the `snippet_full` promotion) without any
    /// network. Uses a distinctive search_id so it can't collide with a real
    /// search's file.
    #[test]
    fn offload_write_then_read_chunk_round_trips_full_snippets() {
        let search_id = format!("test-{}", new_search_id());
        let results = vec![
            SearchItem {
                id: 1,
                title: "First".into(),
                domain: "e.com".into(),
                url: "https://e.com/1".into(),
                date: Some("2025-01-01".into()),
                snippet: "short".into(),
                snippet_full: "the full uncapped body text".into(),
                engine: "brave".into(),
            },
            SearchItem {
                id: 2,
                title: "Second".into(),
                domain: "f.com".into(),
                url: "https://f.com/2".into(),
                date: None,
                snippet: "short2".into(),
                snippet_full: "second full body".into(),
                engine: "duckduckgo".into(),
            },
        ];
        write_offload(&search_id, "q", &results)
            .expect("offload write should succeed in a test home");

        let out = web_search_read_chunk(&search_id, &[1, 2]);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["status"], "success");
        let data = v["data"].as_array().unwrap();
        assert_eq!(data.len(), 2);
        // read_chunk promotes snippet_full into `snippet`.
        assert_eq!(data[0]["snippet"], "the full uncapped body text");
        assert_eq!(data[1]["snippet"], "second full body");
        assert!(data[0].get("snippet_full").is_none());

        // Unknown ids in the same call are simply skipped.
        let partial = web_search_read_chunk(&search_id, &[2, 999]);
        let pv: Value = serde_json::from_str(&partial).unwrap();
        assert_eq!(pv["data"].as_array().unwrap().len(), 1);

        // All-unknown ids is a distinct, actionable error.
        let none = web_search_read_chunk(&search_id, &[999]);
        let nv: Value = serde_json::from_str(&none).unwrap();
        assert_eq!(nv["error_code"], "ID_NOT_FOUND");

        let _ = std::fs::remove_file(offload_path(&search_id));
    }

    /// The char cap used to be skipped entirely for the first item, so a
    /// single oversized `snippet_full` came back whole and the documented
    /// ceiling meant nothing. The first item must still be *returned* — the
    /// caller asked for it — but truncated to the cap like any other.
    #[test]
    fn the_first_item_is_capped_rather_than_exempted() {
        let search_id = format!("test-{}", new_search_id());
        let huge = "z".repeat(READ_CHUNK_MAX_CHARS * 3);
        let results = vec![SearchItem {
            id: 1,
            title: "T".into(),
            domain: "e.com".into(),
            url: "https://e.com/1".into(),
            date: None,
            snippet: "short".into(),
            snippet_full: huge,
            engine: "test".into(),
        }];
        write_offload(&search_id, "q", &results)
            .expect("offload write should succeed in a test home");

        let out = web_search_read_chunk(&search_id, &[1]);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["status"], "success", "the item must still come back: {v}");
        let returned = v["data"][0]["snippet"].as_str().unwrap().chars().count();
        assert!(
            returned <= READ_CHUNK_MAX_CHARS,
            "first item returned {returned} chars, over the {READ_CHUNK_MAX_CHARS} cap"
        );
        assert_eq!(v["truncated"], json!(true), "truncation must be declared");

        let _ = std::fs::remove_file(offload_path(&search_id));
    }

    /// A hostile or broken endpoint must not be able to park a tool call for
    /// an arbitrary length of time by naming one in a header.
    #[test]
    fn the_retry_after_ceiling_is_bounded_and_usable() {
        const { assert!(MAX_RETRY_AFTER_SECONDS > 0.0) };
        // A tool call should not sit on a rate-limit sleep longer than this.
        const { assert!(MAX_RETRY_AFTER_SECONDS <= 60.0) };
        // The clamp is what the call site applies to the parsed header.
        assert_eq!(
            86_400.0_f64.clamp(0.0, MAX_RETRY_AFTER_SECONDS),
            MAX_RETRY_AFTER_SECONDS
        );
        assert_eq!((-5.0_f64).clamp(0.0, MAX_RETRY_AFTER_SECONDS), 0.0);
    }

    #[test]
    fn read_chunk_caps_ids_at_five_and_flags_it() {
        let search_id = format!("test-{}", new_search_id());
        let results: Vec<SearchItem> = (1..=8)
            .map(|i| SearchItem {
                id: i,
                title: format!("T{i}"),
                domain: "e.com".into(),
                url: format!("https://e.com/{i}"),
                date: None,
                snippet: "s".into(),
                snippet_full: "f".into(),
                engine: "brave".into(),
            })
            .collect();
        write_offload(&search_id, "q", &results)
            .expect("offload write should succeed in a test home");

        let out = web_search_read_chunk(&search_id, &[1, 2, 3, 4, 5, 6, 7, 8]);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["data"].as_array().unwrap().len(), READ_CHUNK_MAX_IDS);
        assert_eq!(v["metadata"]["ids_truncated_to"], json!(READ_CHUNK_MAX_IDS));

        let _ = std::fs::remove_file(offload_path(&search_id));
    }
}
