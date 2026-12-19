//! Firecrawl's search API: the key-free default, and the keyed one when the
//! user adds a Firecrawl key.
//!
//! Without a key, Firecrawl's `/v2/search` answers anyone, capped per IP
//! address per day (requests and credits, neither number published; the
//! counters reset at 00:00 UTC). On 2026-12-15 it returned on-topic results
//! in 1-2 s for every query that DuckDuckGo blocked and Bing answered with
//! junk from this computer. A free Firecrawl key (1,000 credits a month, no
//! card) lifts the per-address cap.
//!
//! Key-free calls ask for at most [`KEYLESS_MAX_RESULTS`] results, so one
//! search never spends more than the smallest charge of the shared daily
//! allowance. A key-free 429 means that allowance is spent: Firecrawl is left
//! alone until the reset (or the `Retry-After` it gives), and search falls
//! back to the other engines. A keyed call that fails for its key (rejected,
//! out of credits, over its rate) is retried once without the key.
//!
//! Firecrawl takes no language parameter; the query's own language decides.

use std::time::Duration;

use serde_json::{json, Value};

use crate::search::{domain_of, split_snippet, Locale, SearchItem};

const ENDPOINT: &str = "https://api.firecrawl.dev/v2/search";
/// The free, side-effect-free call used to check a key (credit usage).
pub const KEY_CHECK_ENDPOINT: &str = "https://api.firecrawl.dev/v2/team/credit-usage";

/// The most results one key-free call asks for.
pub const KEYLESS_MAX_RESULTS: usize = 5;
/// The most results one keyed call asks for (2 credits per 10).
pub const KEYED_MAX_RESULTS: usize = 20;

/// The breaker names the two kinds of call are paused under: a spent
/// key-free allowance says nothing about a key, and the other way round.
const KEYLESS: &str = "firecrawl";
const KEYED: &str = "firecrawl-key";

/// Longest a keyed call waits on a per-minute `Retry-After` before giving up
/// on the key for this search.
const MAX_KEYED_RETRY_WAIT: Duration = Duration::from_secs(10);
/// How long a key-free 429 pauses Firecrawl when it gives no `Retry-After`.
const DEFAULT_KEYLESS_PAUSE: Duration = Duration::from_secs(60 * 60);
/// Bounds on a `Retry-After` honoured as a pause: at least a minute, so a
/// spent allowance is not asked again on the next search, and at most a day.
const MIN_PAUSE: Duration = Duration::from_secs(60);
const MAX_PAUSE: Duration = Duration::from_secs(24 * 60 * 60);
/// How long a key out of credits is left alone.
const OUT_OF_CREDITS_PAUSE: Duration = Duration::from_secs(60 * 60);

/// Why a Firecrawl call failed. `kind` is the word recorded in the
/// response's `metadata.engines`.
#[derive(Debug, Clone, PartialEq)]
pub enum FirecrawlFailure {
    /// Left alone after an earlier 429 or 402.
    Paused,
    RateLimited,
    OutOfCredits,
    Auth,
    Network(String),
    Api(String),
}

impl FirecrawlFailure {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Paused => "paused",
            Self::RateLimited => "rate_limited",
            Self::OutOfCredits => "out_of_credits",
            Self::Auth => "auth",
            Self::Network(_) => "network",
            Self::Api(_) => "api",
        }
    }

    /// A failure that belongs to the key, which a key-free call may avoid.
    fn is_the_keys(&self) -> bool {
        matches!(
            self,
            Self::Paused | Self::RateLimited | Self::OutOfCredits | Self::Auth
        )
    }
}

/// What a search with Firecrawl came to.
#[derive(Debug)]
pub struct FirecrawlOutcome {
    pub results: Result<Vec<SearchItem>, FirecrawlFailure>,
    /// How the keyed call went when a key was set and it failed; `None` when
    /// there was no key or it worked.
    pub key_failure: Option<FirecrawlFailure>,
}

/// Brave's `freshness` (`pd`, `pw`, `pm`, `py`, or
/// `YYYY-MM-DDtoYYYY-MM-DD`) as Firecrawl's `tbs`. Anything else is not
/// passed on: an unfiltered search beats a rejected one.
pub fn tbs_for(freshness: &str) -> Option<String> {
    let f = freshness.trim();
    let period = match f {
        "pd" => Some("qdr:d"),
        "pw" => Some("qdr:w"),
        "pm" => Some("qdr:m"),
        "py" => Some("qdr:y"),
        _ => None,
    };
    if let Some(p) = period {
        return Some(p.to_string());
    }
    let (from, to) = f.split_once("to")?;
    let us_date = |iso: &str| -> Option<String> {
        let mut parts = iso.trim().split('-');
        let (y, m, d) = (parts.next()?, parts.next()?, parts.next()?);
        let digits = |s: &str, n: usize| s.len() == n && s.chars().all(|c| c.is_ascii_digit());
        if parts.next().is_some() || !digits(y, 4) || !digits(m, 2) || !digits(d, 2) {
            return None;
        }
        Some(format!("{m}/{d}/{y}"))
    };
    Some(format!(
        "cdr:1,cd_min:{},cd_max:{}",
        us_date(from)?,
        us_date(to)?
    ))
}

/// The request body for one search.
pub fn request_body(
    query: &str,
    count: usize,
    keyed: bool,
    locale: Locale<'_>,
    freshness: Option<&str>,
) -> Value {
    let max = if keyed {
        KEYED_MAX_RESULTS
    } else {
        KEYLESS_MAX_RESULTS
    };
    let mut body = json!({
        "query": query.chars().take(500).collect::<String>(),
        "limit": count.clamp(1, max),
        "timeout": 20_000,
    });
    if let Some(country) = Locale::code(locale.country) {
        body["country"] = json!(country.to_ascii_uppercase());
    }
    if let Some(tbs) = freshness.and_then(tbs_for) {
        body["tbs"] = json!(tbs);
    }
    body
}

/// Reads `data.web[]` (or a bare `data[]`, which one documented example
/// shows) into results. Infallible: an unexpected shape yields none.
pub fn parse_results(payload: &Value) -> Vec<SearchItem> {
    let data = payload.get("data");
    let list = data
        .and_then(|d| d.get("web"))
        .or(data)
        .and_then(Value::as_array);
    let Some(list) = list else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|r| {
            let url = r.get("url")?.as_str()?.trim();
            if !(url.starts_with("http://") || url.starts_with("https://")) {
                return None;
            }
            let title = r.get("title").and_then(Value::as_str).unwrap_or("").trim();
            let description = r
                .get("description")
                .or_else(|| r.get("snippet"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let (snippet, snippet_full) = split_snippet(description, description);
            Some(SearchItem {
                id: 0,
                title: if title.is_empty() { url } else { title }.to_string(),
                domain: domain_of(url),
                url: url.to_string(),
                date: None,
                snippet,
                snippet_full,
                engine: "firecrawl".to_string(),
            })
        })
        .collect()
}

fn retry_after(response: &reqwest::Response) -> Option<Duration> {
    response
        .headers()
        .get("Retry-After")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|s| s.is_finite() && *s >= 0.0)
        .map(Duration::from_secs_f64)
}

/// One call, keyed or not, with one short retry for a keyed per-minute 429.
async fn call(
    client: &reqwest::Client,
    key: Option<&str>,
    body: &Value,
) -> Result<Vec<SearchItem>, FirecrawlFailure> {
    let breaker = if key.is_some() { KEYED } else { KEYLESS };
    if crate::ratelimit::is_paused(breaker) {
        return Err(FirecrawlFailure::Paused);
    }
    for attempt in 0..2 {
        let mut request = client
            .post(ENDPOINT)
            .header("Accept", "application/json")
            .header(
                "User-Agent",
                concat!("kitty-web/", env!("CARGO_PKG_VERSION")),
            )
            .json(body);
        if let Some(key) = key {
            request = request.bearer_auth(key);
        }
        let response = request
            .send()
            .await
            .map_err(|e| FirecrawlFailure::Network(e.to_string()))?;
        let status = response.status().as_u16();
        let wait = retry_after(&response);
        match status {
            429 if key.is_some() => {
                // A key's per-minute limit: worth one short wait.
                if attempt == 0 && wait.is_some_and(|w| w <= MAX_KEYED_RETRY_WAIT) {
                    tokio::time::sleep(wait.unwrap_or_default()).await;
                    continue;
                }
                return Err(FirecrawlFailure::RateLimited);
            }
            429 => {
                // The key-free daily allowance is spent.
                let pause = wait
                    .unwrap_or(DEFAULT_KEYLESS_PAUSE)
                    .clamp(MIN_PAUSE, MAX_PAUSE);
                crate::ratelimit::pause(breaker, pause);
                return Err(FirecrawlFailure::RateLimited);
            }
            402 => {
                crate::ratelimit::pause(breaker, OUT_OF_CREDITS_PAUSE);
                return Err(FirecrawlFailure::OutOfCredits);
            }
            401 | 403 => {
                // Pause a bad key briefly so every search doesn't waste an HTTP
                // round trip before falling back to key-free search.
                crate::ratelimit::pause(breaker, Duration::from_secs(300));
                return Err(FirecrawlFailure::Auth);
            }
            _ => {}
        }
        if !(200..300).contains(&status) {
            return Err(FirecrawlFailure::Api(format!("HTTP {status}")));
        }
        let bytes = crate::scrape::read_body_capped(response, crate::scrape::SCRAPE_MAX_BODY_BYTES)
            .await
            .map_err(|e| match e {
                crate::scrape::BodyReadError::TooLarge => {
                    FirecrawlFailure::Api("response body exceeded the download cap".to_string())
                }
                crate::scrape::BodyReadError::Network(e) => {
                    FirecrawlFailure::Network(e.to_string())
                }
            })?;
        let payload: Value = serde_json::from_slice(&bytes)
            .map_err(|e| FirecrawlFailure::Api(format!("unparseable response: {e}")))?;
        if payload.get("success").and_then(Value::as_bool) == Some(false) {
            let error = payload
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("unsuccessful");
            return Err(FirecrawlFailure::Api(error.chars().take(200).collect()));
        }
        return Ok(parse_results(&payload));
    }
    Err(FirecrawlFailure::RateLimited)
}

fn shared_client() -> Result<&'static reqwest::Client, String> {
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

/// Searches Firecrawl with the host's key when there is one, falling back to
/// a key-free call when the key is the problem.
pub async fn search(
    query: &str,
    count: usize,
    locale: Locale<'_>,
    freshness: Option<&str>,
) -> FirecrawlOutcome {
    let client = match shared_client() {
        Ok(c) => c,
        Err(e) => {
            return FirecrawlOutcome {
                results: Err(FirecrawlFailure::Network(e)),
                key_failure: None,
            }
        }
    };
    let key = crate::config::current().firecrawl_api_key.clone();
    let mut key_failure = None;
    if !key.is_empty() {
        let body = request_body(query, count, true, locale, freshness);
        match call(client, Some(&key), &body).await {
            Ok(results) => {
                return FirecrawlOutcome {
                    results: Ok(results),
                    key_failure: None,
                }
            }
            Err(e) if e.is_the_keys() => key_failure = Some(e),
            Err(e) => {
                return FirecrawlOutcome {
                    results: Err(e),
                    key_failure: None,
                }
            }
        }
    }
    let body = request_body(query, count, false, locale, freshness);
    FirecrawlOutcome {
        results: call(&client, None, &body).await,
        key_failure,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_keyless_call_asks_for_at_most_five() {
        let body = request_body("q", 10, false, Locale::default(), None);
        assert_eq!(body["limit"], 5);
        let body = request_body("q", 3, false, Locale::default(), None);
        assert_eq!(body["limit"], 3);
        let body = request_body("q", 50, true, Locale::default(), None);
        assert_eq!(body["limit"], KEYED_MAX_RESULTS);
    }

    #[test]
    fn country_and_freshness_are_passed_through() {
        let locale = Locale {
            lang: Some("de"),
            country: Some("de"),
        };
        let body = request_body("q", 5, false, locale, Some("pw"));
        assert_eq!(body["country"], "DE");
        assert_eq!(body["tbs"], "qdr:w");
        let body = request_body("q", 5, false, Locale::default(), None);
        assert!(body.get("country").is_none());
        assert!(body.get("tbs").is_none());
    }

    #[test]
    fn freshness_maps_to_tbs() {
        assert_eq!(tbs_for("pd").as_deref(), Some("qdr:d"));
        assert_eq!(tbs_for("py").as_deref(), Some("qdr:y"));
        assert_eq!(
            tbs_for("2026-01-05to2026-02-28").as_deref(),
            Some("cdr:1,cd_min:01/05/2026,cd_max:02/28/2026")
        );
        assert_eq!(tbs_for("yesterday"), None);
        assert_eq!(tbs_for("2026-1-5to2026-02-28"), None);
    }

    /// The shape keyless search returned on 2026-12-15.
    #[test]
    fn parses_the_web_list() {
        let payload = json!({
            "success": true,
            "data": {"web": [
                {"url": "https://www.reddit.com/r/explainlikeimfive/comments/x/eli5/",
                 "title": "ELI5: How do sourdough starters work?",
                 "description": "I see people talk about a hundred year old starter",
                 "position": 1},
                {"url": "javascript:alert(1)", "title": "bad"},
                {"url": "https://example.com/no-title", "description": ""}
            ]},
            "creditsUsed": 2
        });
        let items = parse_results(&payload);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].domain, "www.reddit.com");
        assert_eq!(items[0].engine, "firecrawl");
        assert!(items[0].snippet.starts_with("I see people"));
        assert_eq!(items[1].title, "https://example.com/no-title");
    }

    #[test]
    fn a_bare_data_list_and_junk_shapes_are_tolerated() {
        let bare = json!({"data": [{"url": "https://a.example/", "title": "A"}]});
        assert_eq!(parse_results(&bare).len(), 1);
        assert!(parse_results(&json!({"data": {"web": "nope"}})).is_empty());
        assert!(parse_results(&json!({})).is_empty());
    }
}
