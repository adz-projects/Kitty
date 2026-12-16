//! rmcp server exposing the web tools.
//!
//! Tool names are byte-identical to `kitty_docs_web.py`'s registrations —
//! adaptive-pathway keys learned routing preferences on the literal name
//! string, so renaming any of them orphans that history (see
//! `docs/PLUGINS.md`). Tool *descriptions* are likewise carried over close to
//! verbatim: they're the model-visible contract, and rewording them changes
//! tool-selection behavior for no benefit.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{ServerCapabilities, ServerInfo};
use rmcp::{tool, tool_handler, tool_router, ServerHandler};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::config::InProcessConfig;
use crate::envelope::error_response;
use crate::{docfind, scrape, search};

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WebSearchRequest {
    /// The search query.
    pub query: String,
    /// Number of results. <=5 uses Brave if configured, else Firecrawl with
    /// Wikipedia; 6-10 queries Brave and Firecrawl together; >10
    /// additionally returns a keyword index instead of full detail. Without
    /// a Firecrawl key, Firecrawl returns at most 5.
    pub count: Option<u32>,
    /// Two-letter language code for results, e.g. "en". Picks Brave's
    /// language and Wikipedia's edition; Firecrawl follows the query's own
    /// language. Unset searches in English.
    pub search_lang: Option<String>,
    /// Recency filter "pd" (day), "pw" (week), "pm" (month), "py" (year) or
    /// "YYYY-MM-DDtoYYYY-MM-DD". Applied by Brave and Firecrawl; Wikipedia is
    /// skipped for a filtered search.
    pub freshness: Option<String>,
    /// Two-letter country code to localize results to, e.g. "US" or "DE".
    /// Applied on every engine; unset searches without a region.
    pub country: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WebSearchReadChunkRequest {
    /// The search_id returned by a prior lean_web_search call.
    pub search_id: String,
    /// Result ids to expand. At most 5 are honored per call.
    pub ids: Vec<i64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WebScrapeRequest {
    /// The URL to scrape.
    pub url: String,
    /// Optional keyword filter — returns only the markdown blocks matching it.
    pub query: Option<String>,
    /// "markdown" (default) or "text".
    pub output_format: Option<String>,
    /// Markdown-block offset to start from, for paging long pages.
    pub offset: Option<u32>,
    /// Character cap on the returned body. Defaults to 12000.
    pub max_chars: Option<u32>,
    /// Keep [label](url) links in the output instead of flattening to label.
    pub include_links: Option<bool>,
    /// Favor precision over recall in body extraction. Default favors recall.
    pub favor_precision: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FindDocumentRequest {
    /// The document's title, as exactly as you know it.
    pub title: String,
    /// Optional publisher or author organization, to narrow the search.
    pub publisher: Option<String>,
    /// File type to look for: "pdf" (default), "docx", "xlsx", "xls" or "csv".
    pub file_type: Option<String>,
}

#[derive(Debug, Clone)]
pub struct KittyWebServer {
    tool_router: ToolRouter<Self>,
    /// What the host configured; every tool call runs inside it (see
    /// `call_tool` and `crate::config`).
    config: Arc<InProcessConfig>,
}

impl Default for KittyWebServer {
    fn default() -> Self {
        Self::new()
    }
}

impl KittyWebServer {
    pub fn new() -> Self {
        Self::with_config(InProcessConfig::from_env())
    }

    /// A server configured explicitly rather than from the process
    /// environment - what an in-process host builds.
    pub fn with_config(config: InProcessConfig) -> Self {
        Self {
            tool_router: Self::web_tool_router(),
            config: Arc::new(config),
        }
    }

    /// Sorted list of every registered tool name — used by `tests/protocol.rs`
    /// to pin the exact tool surface. Renaming any entry here orphans
    /// adaptive-pathway's learned routing for that tool, so this list must
    /// never be "tidied."
    pub fn tool_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .tool_router
            .list_all()
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();
        names.sort();
        names
    }
}

/// Runs `f`, converting a panic into the same `INTERNAL_PANIC` structured
/// error every other failure path returns — a malformed/adversarial input
/// must not kill the whole server process (and every subsequent call in the
/// session) the way `panic = "abort"` would. Mirrors kitty-tools' `guarded`.
fn guarded(f: impl FnOnce() -> String) -> String {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(s) => s,
        Err(_) => panic_envelope(),
    }
}

fn panic_envelope() -> String {
    error_response(
        "INTERNAL_PANIC",
        "An internal error occurred while processing this request.",
        None,
        Some(
            "Retry with a different input; if this persists, the input may be malformed \
             in a way this tool doesn't yet handle.",
        ),
    )
}

/// The async analogue of `guarded` for the network-bound tools (audit #132):
/// a panic anywhere in the future — including inside an `.await`ed extraction
/// pipeline — becomes the same structured `INTERNAL_PANIC` envelope instead
/// of unwinding the rmcp task. `catch_unwind` can't wrap a future directly,
/// so each poll is guarded individually; a panicked poll resolves the whole
/// future to the envelope.
async fn guarded_async<F>(fut: F) -> String
where
    F: std::future::Future<Output = String>,
{
    let mut fut = std::pin::pin!(fut);
    std::future::poll_fn(
        |cx| match catch_unwind(AssertUnwindSafe(|| fut.as_mut().poll(cx))) {
            Ok(poll) => poll,
            Err(_) => std::task::Poll::Ready(panic_envelope()),
        },
    )
    .await
}

#[tool_router(router = web_tool_router)]
impl KittyWebServer {
    #[tool(
        name = "lean_web_search",
        description = "Searches the web. count<=5 (default): Brave if configured, otherwise Firecrawl with a relevant Wikipedia article. count 6-10: queries Brave AND Firecrawl for broader coverage, still returned inline. count>10: same broadened fetch, but the full result set is offloaded to disk and a compact keyword index is returned instead of full detail. Every call returns a search_id; a large inline reply may be auto-downgraded to the keyword index (see \"downgraded_to_index\" in the response metadata). Follow up with lean_web_search_read_chunk for full detail on any id."
    )]
    pub async fn web_search(&self, Parameters(req): Parameters<WebSearchRequest>) -> String {
        guarded_async(search::web_search(
            &req.query,
            req.count.unwrap_or(5) as usize,
            req.search_lang.as_deref(),
            req.freshness.as_deref(),
            req.country.as_deref(),
        ))
        .await
    }

    #[tool(
        name = "lean_web_search_read_chunk",
        description = "Fetches full url/snippet/date detail for specific result ids from a prior lean_web_search call — every search returns a search_id, not just the keyword-index ones."
    )]
    pub fn web_search_read_chunk(
        &self,
        Parameters(req): Parameters<WebSearchReadChunkRequest>,
    ) -> String {
        guarded(move || search::web_search_read_chunk(&req.search_id, &req.ids))
    }

    #[tool(
        name = "lean_web_scrape",
        description = "Scrapes a URL into clean Markdown (or plain text) for an LLM to read. offset and the response's metadata.next_offset page through long pages by markdown block, without severing a table or heading mid-cut. A page whose content is loaded by JavaScript is read from the data it ships (framework state, JSON-LD, noscript; metadata.extracted_from says which), or from its AMP, WordPress API or feed version (metadata.source). A blocked, broken or vanished page may be answered from the Wayback Machine; the message then gives the snapshot date. Document files the page links or hides (e.g. a report behind an email form) are listed in document_candidates. A URL that returns a document or text file rather than a page (pdf, docx, xlsx, xls, csv, tsv, txt, md, json, xml, yaml, toml, log) is downloaded to the cache and its local path is returned as cached_path, along with a file_type and a hint naming the reader to call on it next (lean_pdf_read_text, lean_word_read_text, lean_excel_inspect, or lean_file_read). Types nothing can read (archives, executables, media) are still refused. favor_precision=True favors precision over recall; the default favors recall, since documentation/API-reference pages often lose sidebars and short definition blocks under the precision-favoring mode."
    )]
    pub async fn web_scrape(&self, Parameters(req): Parameters<WebScrapeRequest>) -> String {
        guarded_async(scrape::web_scrape(
            &req.url,
            req.query.as_deref(),
            req.output_format.as_deref().unwrap_or("markdown"),
            req.offset.unwrap_or(0) as usize,
            req.max_chars.map(|c| c as usize),
            req.include_links.unwrap_or(false),
            req.favor_precision.unwrap_or(false),
        ))
        .await
    }

    #[tool(
        name = "lean_web_find_document",
        description = "Finds a named report, paper or dataset as a downloadable file, by searching for its title as a file (\"title\" filetype:pdf) and as a plain query. Use it when a page gates a document behind an email form or login, or the link you have is dead: the same file is often published elsewhere (the publisher's CDN, a repository, a press kit). Results are ranked direct file links first, by how much of the title they match; download one with lean_web_scrape. A copy found elsewhere can be a different edition, so check it."
    )]
    pub async fn web_find_document(
        &self,
        Parameters(req): Parameters<FindDocumentRequest>,
    ) -> String {
        guarded_async(docfind::find_document(
            &req.title,
            req.publisher.as_deref(),
            req.file_type.as_deref(),
        ))
        .await
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for KittyWebServer {
    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
    }

    /// The generated dispatch, run inside this server's configuration so the
    /// tools below it read the host's settings rather than the process
    /// environment.
    async fn call_tool(
        &self,
        request: rmcp::model::CallToolRequestParams,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<rmcp::model::CallToolResult, rmcp::ErrorData> {
        let tcc = rmcp::handler::server::tool::ToolCallContext::new(self, request, context);
        crate::config::scope(self.config.clone(), self.tool_router.call(tcc)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_surface_is_exactly_the_web_tools() {
        // Pinned deliberately: these names are what adaptive-pathway's
        // learned routing is keyed on, and what `kitty_docs_web.py`
        // registered. Adding a tool here is fine; renaming one is not.
        assert_eq!(
            KittyWebServer::new().tool_names(),
            vec![
                "lean_web_find_document".to_string(),
                "lean_web_scrape".to_string(),
                "lean_web_search".to_string(),
                "lean_web_search_read_chunk".to_string(),
            ]
        );
    }

    #[test]
    fn guarded_converts_a_panic_into_a_structured_error() {
        let out = guarded(|| panic!("boom"));
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["status"], "error");
        assert_eq!(v["error_code"], "INTERNAL_PANIC");
    }

    #[tokio::test]
    async fn guarded_async_converts_a_panicking_future_into_a_structured_error() {
        let out = guarded_async(async { panic!("boom") }).await;
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["status"], "error");
        assert_eq!(v["error_code"], "INTERNAL_PANIC");

        // A non-panicking future passes through untouched.
        let out = guarded_async(async { "fine".to_string() }).await;
        assert_eq!(out, "fine");
    }
}
