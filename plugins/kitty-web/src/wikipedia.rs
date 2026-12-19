//! Wikipedia's search API, alongside Firecrawl when there is no Brave key.
//!
//! Official, free, keyless and stable, and on-topic for reference questions
//! where the scraped engines failed (sourdough, the AI Act, TextTiling's
//! author). It has no news, reviews or product pages, so it only ever adds
//! a result or two to another engine's, and it is not asked at all when the
//! search is filtered by date. Its search is literal and returns tangential
//! articles for a query it has no page about, so its results go through the
//! same relevance check as the scraped engines.
//!
//! The wiki is the one in the search's language (`de` searches
//! de.wikipedia.org), English when none was asked for.

use std::time::Duration;

use serde_json::Value;

use crate::search::{split_snippet, Locale, SearchItem};

/// Results asked for per search: more than are ever shown, so the relevance
/// check has a choice.
pub const FETCH: usize = 3;

/// A descriptive client name, as Wikimedia's user-agent policy asks.
///
/// Without contact details (a website or an email address) Wikimedia counts
/// a client as unidentified and allows it 10 requests a minute per address;
/// with them, 200. A fan-out of delegates can pass 10 in a minute, which is
/// what the pause on a 429 below is for. The contact is the user's own,
/// given in Kitty's Settings ([`crate::config::CONTACT_ENV`]); none is sent
/// unless they give one.
const CLIENT: &str = concat!("kitty-web/", env!("CARGO_PKG_VERSION"));
const DESCRIPTION: &str = "Kitty desktop assistant; web search tool";

/// The longest contact sent. An email address or a home page fits easily.
const MAX_CONTACT_CHARS: usize = 200;

/// `raw` as a contact for the user agent, or `None` when it is not an email
/// address or an http(s) address. The user agent's comment is parenthesised
/// and split on `;`, so neither may appear in it, nor anything but printable
/// ASCII.
pub fn contact_token(raw: &str) -> Option<&str> {
    let c = raw.trim();
    if c.is_empty()
        || c.len() > MAX_CONTACT_CHARS
        || !c
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b'(' | b')' | b';' | b'"' | b'\\'))
    {
        return None;
    }
    let lower = c.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        let url = url::Url::parse(c).ok()?;
        return url.host_str().filter(|h| h.contains('.')).map(|_| c);
    }
    let (local, domain) = c.split_once('@')?;
    let valid_domain = domain.contains('.')
        && !domain.contains('@')
        && !domain.starts_with('.')
        && !domain.ends_with('.');
    (!local.is_empty() && valid_domain).then_some(c)
}

/// The user agent sent to Wikipedia, with the user's contact when they gave
/// a usable one.
pub fn user_agent(contact: &str) -> String {
    match contact_token(contact) {
        Some(c) => format!("{CLIENT} ({DESCRIPTION}; {c})"),
        None => format!("{CLIENT} ({DESCRIPTION})"),
    }
}

/// The breaker name Wikipedia is paused under after a 429.
const BREAKER: &str = "wikipedia";
/// How long a 429 without a usable `Retry-After` pauses Wikipedia. Its limits
/// are per minute.
const DEFAULT_PAUSE: Duration = Duration::from_secs(60);
/// Bounds on a `Retry-After` honoured as a pause. Wikimedia asks for at least
/// five seconds.
const MIN_PAUSE: Duration = Duration::from_secs(5);
const MAX_PAUSE: Duration = Duration::from_secs(10 * 60);

/// The wiki searched for `locale`.
pub fn wiki_host(locale: Locale<'_>) -> String {
    let lang = Locale::code(locale.lang).unwrap_or_else(|| "en".to_string());
    format!("{lang}.wikipedia.org")
}

/// The article's address on `host`.
fn article_url(host: &str, title: &str) -> Option<String> {
    let mut url = url::Url::parse(&format!("https://{host}/wiki/")).ok()?;
    url.path_segments_mut()
        .ok()?
        .pop_if_empty()
        .push(&title.replace(' ', "_"));
    Some(url.to_string())
}

/// The snippet's text: the API marks matches with `<span>` and escapes
/// entities.
fn snippet_text(html: &str) -> String {
    let fragment = scraper::Html::parse_fragment(html);
    let text: String = fragment.root_element().text().collect();
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Reads `query.search[]` into results. Infallible: an unexpected shape
/// yields none.
pub fn parse_results(payload: &Value, host: &str) -> Vec<SearchItem> {
    let Some(list) = payload
        .get("query")
        .and_then(|q| q.get("search"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|r| {
            let title = r.get("title")?.as_str()?.trim();
            if title.is_empty() {
                return None;
            }
            let url = article_url(host, title)?;
            let text = snippet_text(r.get("snippet").and_then(Value::as_str).unwrap_or(""));
            let (snippet, snippet_full) = split_snippet(&text, &text);
            Some(SearchItem {
                id: 0,
                title: format!("{title} - Wikipedia"),
                domain: host.to_string(),
                url,
                date: None,
                snippet,
                snippet_full,
                engine: "wikipedia".to_string(),
            })
        })
        .collect()
}

/// Searches the locale's Wikipedia. The error is the word recorded in the
/// response's `metadata.engines`.
pub async fn search(
    query: &str,
    count: usize,
    locale: Locale<'_>,
) -> Result<Vec<SearchItem>, &'static str> {
    if crate::ratelimit::is_paused(BREAKER) {
        return Err("paused");
    }
    let host = wiki_host(locale);
    static CLIENT: std::sync::OnceLock<Option<reqwest::Client>> = std::sync::OnceLock::new();
    let Some(client) = CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .connect_timeout(Duration::from_secs(5))
            .build()
            .ok()
    }) else {
        return Err("network");
    };
    // MediaWiki `srsearch` rejects queries over 300 chars.
    let query: String = query.chars().take(300).collect();
    let limit = count.clamp(1, 10).to_string();
    let response = client
        .get(format!("https://{host}/w/api.php"))
        .query(&[
            ("action", "query"),
            ("list", "search"),
            ("srsearch", query.as_str()),
            ("srlimit", limit.as_str()),
            ("srprop", "snippet"),
            ("format", "json"),
            ("formatversion", "2"),
            ("utf8", "1"),
        ])
        .header("User-Agent", user_agent(&crate::config::current().contact))
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|_| "network")?;
    let status = response.status().as_u16();
    if status == 429 {
        let wait = response
            .headers()
            .get("Retry-After")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(Duration::from_secs)
            .unwrap_or(DEFAULT_PAUSE);
        crate::ratelimit::pause(BREAKER, wait.clamp(MIN_PAUSE, MAX_PAUSE));
        return Err("rate_limited");
    }
    if status != 200 {
        return Err("http_error");
    }
    let bytes = crate::scrape::read_body_capped(response, crate::scrape::SCRAPE_MAX_BODY_BYTES)
        .await
        .map_err(|_| "network")?;
    let payload: Value = serde_json::from_slice(&bytes).map_err(|_| "api")?;
    Ok(parse_results(&payload, &host))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_wiki_follows_the_language() {
        assert_eq!(wiki_host(Locale::default()), "en.wikipedia.org");
        let de = Locale {
            lang: Some("DE"),
            country: None,
        };
        assert_eq!(wiki_host(de), "de.wikipedia.org");
        let junk = Locale {
            lang: Some("../x"),
            country: None,
        };
        assert_eq!(wiki_host(junk), "en.wikipedia.org");
    }

    #[test]
    fn parses_titles_snippets_and_addresses() {
        let payload = json!({"query": {"search": [
            {"title": "Sourdough",
             "snippet": "<span class=\"searchmatch\">Sourdough</span> is bread made with a &quot;starter&quot;"},
            {"title": "Artificial Intelligence Act (EU)", "snippet": ""},
            {"title": "", "snippet": "untitled"}
        ]}});
        let items = parse_results(&payload, "en.wikipedia.org");
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].title, "Sourdough - Wikipedia");
        assert_eq!(items[0].url, "https://en.wikipedia.org/wiki/Sourdough");
        assert_eq!(
            items[0].snippet,
            "Sourdough is bread made with a \"starter\""
        );
        assert_eq!(
            items[1].url,
            "https://en.wikipedia.org/wiki/Artificial_Intelligence_Act_(EU)"
        );
        assert_eq!(items[1].engine, "wikipedia");
    }

    #[test]
    fn a_contact_joins_the_user_agent_only_when_usable() {
        let plain = user_agent("");
        assert!(plain.ends_with("(Kitty desktop assistant; web search tool)"));
        assert!(user_agent(" me@example.org ")
            .ends_with("(Kitty desktop assistant; web search tool; me@example.org)"));
        assert!(user_agent("https://example.org/me/").ends_with("; https://example.org/me/)"));
        for bad in [
            "me",
            "me@localhost",
            "@example.org",
            "me@example.org; x",
            "me (at) example.org",
            "ftp://example.org",
            "https://localhost/",
            "me@exa\nmple.org",
            "m\u{e9}@example.org",
        ] {
            assert_eq!(user_agent(bad), plain, "{bad:?}");
        }
        assert_eq!(
            user_agent(&format!("{}@example.org", "a".repeat(200))),
            plain
        );
    }

    #[test]
    fn junk_shapes_yield_nothing() {
        assert!(parse_results(&json!({}), "en.wikipedia.org").is_empty());
        assert!(parse_results(&json!({"query": {"search": 3}}), "en.wikipedia.org").is_empty());
    }
}
