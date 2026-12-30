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
    /// How many results (default 5). 6-10 searches more widely; more than 10
    /// returns an index of the results instead of their detail.
    // Routing (`search.rs`): up to 5 uses Brave if configured, else Firecrawl
    // with Wikipedia; 6-10 queries Brave and Firecrawl together. Without a
    // Firecrawl key, Firecrawl returns at most 5.
    pub count: Option<u32>,
    /// Two-letter language code for the results, e.g. "de". Unset means
    /// English.
    // Picks Brave's language and Wikipedia's edition; Firecrawl follows the
    // query's own language.
    pub search_lang: Option<String>,
    /// Only results from the past day "pd", week "pw", month "pm" or year
    /// "py", or from a date range "YYYY-MM-DDtoYYYY-MM-DD". Use this whenever
    /// the prompt asks for up-to-the-minute, current, or recent information
    /// (breaking news, latest releases, current prices, recent benchmarks).
    // Applied by Brave and Firecrawl; Wikipedia is skipped for a filtered
    // search.
    pub freshness: Option<String>,
    /// Two-letter country code to localize the results to, e.g. "US" or
    /// "DE". Unset searches without a region.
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
    /// The URL to scrape. May be omitted when passing `urls`.
    pub url: Option<String>,
    /// More pages to read in the same call, up to 5 besides `url` (or up to 6
    /// when `url` is omitted), fetched at once: one call instead of one per
    /// page. Each page comes back capped at `max_chars` (default 5000 when
    /// several are read). With `path`, pass a directory to save each page as a
    /// numbered file.
    pub urls: Option<Vec<String>>,
    /// Optional keywords: returns only the page's best matching passages.
    pub query: Option<String>,
    /// "markdown" (default) or "text".
    pub output_format: Option<String>,
    /// Markdown-block offset to start from, for paging long pages.
    pub offset: Option<u32>,
    /// Character cap on the returned body. Defaults to 12000.
    pub max_chars: Option<u32>,
    /// Keep [label](url) links in the output instead of flattening to label.
    pub include_links: Option<bool>,
    /// Cut more of the page's surroundings (menus, sidebars), at the risk of
    /// losing small parts of the content. Off by default, since reference
    /// pages lose short definitions that way.
    pub favor_precision: Option<bool>,
    /// Save the whole page's text to this file (a relative path is taken
    /// from the chat's folder), or for a document link the document itself,
    /// instead of returning it. The reply then gives the file, its size and
    /// its opening lines; query, offset and max_chars do not apply. Use it to
    /// keep a page, rather than copying the page's text into a file. Sources
    /// and data go under work/ (e.g. work/sources/); outputs/ only for a file
    /// the user asked for.
    pub path: Option<String>,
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

/// Most pages one `lean_web_scrape` call reads.
const MAX_PAGES_PER_CALL: usize = 6;
/// Each page's cap when a call reads several.
const MULTI_PAGE_CHARS: usize = 5000;

/// Runs the futures together in this task (not spawned: the call's
/// configuration is task-local) and returns their outputs in order.
async fn join_all<'a>(
    mut futs: Vec<std::pin::Pin<Box<dyn std::future::Future<Output = String> + Send + 'a>>>,
) -> Vec<String> {
    let mut out: Vec<Option<String>> = vec![None; futs.len()];
    std::future::poll_fn(|cx| {
        let mut pending = false;
        for (i, f) in futs.iter_mut().enumerate() {
            if out[i].is_none() {
                match f.as_mut().poll(cx) {
                    std::task::Poll::Ready(v) => out[i] = Some(v),
                    std::task::Poll::Pending => pending = true,
                }
            }
        }
        if pending {
            std::task::Poll::Pending
        } else {
            std::task::Poll::Ready(())
        }
    })
    .await;
    out.into_iter().map(Option::unwrap_or_default).collect()
}

/// One reply for several pages: each page's own reply under `pages`, in the
/// order asked, with its `url` on the page itself (not a wrapper object, and
/// not again in its metadata).
fn multi_page_reply(urls: &[String], replies: Vec<String>, skipped: usize) -> String {
    use serde_json::{json, Map, Value};
    let mut ok = 0;
    let pages: Vec<Value> = urls
        .iter()
        .zip(replies)
        .map(|(u, r)| {
            let v: Value = serde_json::from_str(&r).unwrap_or_else(|_| json!({"raw": r}));
            if v.get("status").and_then(|s| s.as_str()) == Some("success") {
                ok += 1;
            }
            let mut page = Map::new();
            page.insert("url".into(), json!(u));
            match v {
                Value::Object(mut obj) => {
                    if let Some(Value::Object(meta)) = obj.get_mut("metadata") {
                        if meta.get("url").and_then(Value::as_str) == Some(u.as_str()) {
                            meta.remove("url");
                        }
                    }
                    obj.remove("url");
                    page.extend(obj);
                }
                other => {
                    page.insert("reply".into(), other);
                }
            }
            Value::Object(page)
        })
        .collect();
    let mut message = format!("Read {ok} of {} pages.", urls.len());
    if skipped > 0 {
        message.push_str(&format!(
            " {skipped} more were not read: at most {MAX_PAGES_PER_CALL} pages a call."
        ));
    }
    if ok == 0 && !urls.is_empty() {
        let err = crate::envelope::error_response(
            "SCRAPE_ALL_FAILED",
            &message,
            None,
            Some("Check the URLs or search with lean_web_search for working links."),
        );
        // The pages as JSON, not as JSON text escaped into a string.
        return match serde_json::from_str::<Value>(&err) {
            Ok(Value::Object(mut obj)) => {
                obj.insert("pages".into(), Value::Array(pages));
                serde_json::to_string(&obj).unwrap_or(err)
            }
            _ => err,
        };
    }
    crate::envelope::success_response(json!({ "pages": pages }), Some(&message), false, None)
}

#[tool_router(router = web_tool_router)]
impl KittyWebServer {
    #[tool(
        name = "lean_web_search",
        description = "Use for: finding pages on the web: results with titles, addresses, snippets and dates.\nNot for: reading a page (lean_web_scrape), a document you know the title of but cannot reach (lean_web_find_document), or a fact already in the chat or its files. Opinions, suggestions and general knowledge rarely need a search.\nHow: search when the answer depends on something recent, or on a specific fact you are not sure of and that matters to the answer. Start with 1-3 focused queries aimed at distinct decision facts (specs, benchmarks, pricing, licensing, limits) rather than generic \"what is X\" lookups; combine the entity with the specific metric or constraint you need. Use `freshness` (\"pd\", \"pw\", \"pm\", \"py\", or a date range) whenever the prompt asks for up-to-the-minute or recent information. Up to 5 results (the default) suits simple lookups; prefer one wider search (`count`: 6-10, which queries multiple engines together) over several narrow `count`: 5 variants; more than 10 returns a compact index instead of detail. At most 3 searches run in the first step and 2 per step after that — read results and open the best 3-4 pages with lean_web_scrape before searching again for anything still missing. Every reply has a search_id for lean_web_search_read_chunk."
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
        description = "Use for: the full detail (address, snippet, date) of results from an earlier lean_web_search.\nNot for: a page's content (lean_web_scrape) or a new search.\nHow: pass the search_id and the results' ids, at most 5 a call."
    )]
    pub fn web_search_read_chunk(
        &self,
        Parameters(req): Parameters<WebSearchReadChunkRequest>,
    ) -> String {
        guarded(move || search::web_search_read_chunk(&req.search_id, &req.ids))
    }

    #[tool(
        name = "lean_web_scrape",
        description = "Use for: reading a web page as Markdown (or plain text), 12,000 characters at a time, or downloading a document a URL points to (PDF, Word, Excel, CSV, text): the reply gives its local path (cached_path) and which reader opens it.\nNot for: finding pages (lean_web_search), or downloading via curl, wget or Invoke-WebRequest in lean_shell (use this tool with `path` instead).\nHow: pass `url` (or `urls` for up to 6 pages at once); continue a single page with metadata.next_offset as offset, or pass `query` for only matching parts. Pass `path` (a file path for one URL, or a folder path for `urls`) to save pages or documents to disk directly, which is faster and exact: sources and data go under work/ (e.g. work/sources/), and outputs/ holds only files the user asked for, such as a document they asked you to download. Once you have enough to write, save a first version of the deliverable before reading more pages to fill gaps. A blocked or vanished page may be answered from an archived copy, with its date; document files a page links to or hides are listed in document_candidates."
    )]
    pub async fn web_scrape(&self, Parameters(req): Parameters<WebScrapeRequest>) -> String {
        let mut urls: Vec<String> = Vec::new();
        if let Some(primary) = req.url.as_deref().map(str::trim).filter(|u| !u.is_empty()) {
            urls.push(primary.to_string());
        }
        for u in req.urls.iter().flatten() {
            let u = u.trim();
            if !u.is_empty() && !urls.iter().any(|x| x == u) {
                urls.push(u.to_string());
            }
        }
        if urls.is_empty() {
            return crate::envelope::error_response(
                "INVALID_ARGUMENT",
                "Provide `url` or at least one entry in `urls`.",
                None,
                None,
            );
        }
        let format = req.output_format.as_deref().unwrap_or("markdown");
        let include_links = req.include_links.unwrap_or(false);
        let favor_precision = req.favor_precision.unwrap_or(false);
        if let Some(path) = req.path.as_deref().filter(|p| !p.trim().is_empty()) {
            if urls.len() == 1 {
                return guarded_async(scrape::web_scrape_to_file(
                    &urls[0],
                    path,
                    format,
                    include_links,
                    favor_precision,
                ))
                .await;
            }
            let dir = std::path::Path::new(path.trim());
            if dir.extension().is_some() && !dir.is_dir() {
                return crate::envelope::error_response(
                    "INVALID_ARGUMENT",
                    "When combining `path` with multiple `urls`, `path` must be a folder (not a single file).",
                    Some(path),
                    Some("Pass a folder path like work/sources, or save one URL per call."),
                );
            }
            let skipped = urls.len().saturating_sub(MAX_PAGES_PER_CALL);
            urls.truncate(MAX_PAGES_PER_CALL);
            let ext = if format == "text" { "txt" } else { "md" };
            let file_paths: Vec<String> = (0..urls.len())
                .map(|i| dir.join(format!("page-{}.{}", i + 1, ext)).to_string_lossy().into_owned())
                .collect();
            let futures: Vec<_> = urls
                .iter()
                .zip(file_paths.iter())
                .map(|(u, file_str)| {
                    Box::pin(guarded_async(scrape::web_scrape_to_file(
                        u,
                        file_str,
                        format,
                        include_links,
                        favor_precision,
                    )))
                        as std::pin::Pin<Box<dyn std::future::Future<Output = String> + Send + '_>>
                })
                .collect();
            let replies = join_all(futures).await;
            let pages: Vec<serde_json::Value> = urls
                .iter()
                .zip(replies.into_iter())
                .map(|(u, raw)| {
                    let parsed: serde_json::Value = serde_json::from_str(&raw)
                        .unwrap_or_else(|_| serde_json::json!({ "raw": raw }));
                    serde_json::json!({ "url": u, "result": parsed })
                })
                .collect();
            let mut msg = format!("Saved {} pages to {}.", pages.len(), dir.display());
            if skipped > 0 {
                msg.push_str(&format!(" ({skipped} extra URLs skipped; max {MAX_PAGES_PER_CALL} per call.)"));
            }
            if let Some(note) = scrape::saved_in_outputs_note(dir) {
                msg.push(' ');
                msg.push_str(note);
            }
            return crate::envelope::success_response(
                serde_json::json!({ "pages": pages, "dir": path }),
                Some(&msg),
                skipped > 0,
                None,
            );
        }
        if urls.len() <= 1 {
            return guarded_async(scrape::web_scrape(
                &urls[0],
                req.query.as_deref(),
                format,
                req.offset.unwrap_or(0) as usize,
                req.max_chars.map(|c| c as usize),
                include_links,
                favor_precision,
            ))
            .await;
        }
        let skipped = urls.len().saturating_sub(MAX_PAGES_PER_CALL);
        urls.truncate(MAX_PAGES_PER_CALL);
        let max_chars = req.max_chars.map(|c| c as usize).unwrap_or(MULTI_PAGE_CHARS);
        let futures: Vec<_> = urls
            .iter()
            .map(|u| {
                Box::pin(guarded_async(scrape::web_scrape(
                    u,
                    req.query.as_deref(),
                    format,
                    0,
                    Some(max_chars),
                    req.include_links.unwrap_or(false),
                    req.favor_precision.unwrap_or(false),
                )))
                    as std::pin::Pin<Box<dyn std::future::Future<Output = String> + Send + '_>>
            })
            .collect();
        let replies = join_all(futures).await;
        multi_page_reply(&urls, replies, skipped)
    }

    #[tool(
        name = "lean_web_find_document",
        description = "Use for: finding a report, paper or dataset as a downloadable file by its title, when a page hides it behind a form or login or its link is dead: copies are often published elsewhere.\nNot for: general searches (lean_web_search) or a document whose link works (lean_web_scrape).\nHow: pass `title` (and `publisher` if known); file links come back best match first. Download one with lean_web_scrape, and check it is the edition you want."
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
        // The chat the engine filed this call under, out of the arguments
        // and into the call's configuration.
        let mut request = request;
        let docs = crate::config::take_docs(&mut request.arguments);
        let config = self
            .config
            .for_chat(crate::config::take_chat(&mut request.arguments))
            .with_docs(docs);
        let tcc = rmcp::handler::server::tool::ToolCallContext::new(self, request, context);
        crate::config::scope(config, self.tool_router.call(tcc)).await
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

    #[tokio::test]
    async fn several_pages_come_back_in_order_in_one_reply() {
        let futs: Vec<std::pin::Pin<Box<dyn std::future::Future<Output = String> + Send>>> = vec![
            Box::pin(async {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                r#"{"status":"success","data":"a"}"#.to_string()
            }),
            Box::pin(async { r#"{"status":"error","error_code":"X"}"#.to_string() }),
        ];
        let replies = join_all(futs).await;
        let urls = vec!["https://a".to_string(), "https://b".to_string()];
        let v: serde_json::Value = serde_json::from_str(&multi_page_reply(&urls, replies, 1)).unwrap();
        assert_eq!(v["data"]["pages"][0]["url"], "https://a");
        assert_eq!(v["data"]["pages"][0]["data"], "a");
        assert_eq!(v["data"]["pages"][1]["error_code"], "X");
        let msg = v["message"].as_str().unwrap_or_default();
        assert!(msg.contains("Read 1 of 2") && msg.contains("1 more"), "{v}");
    }

    #[test]
    fn when_every_page_fails_the_pages_are_json_not_text() {
        let urls = vec!["https://a".to_string()];
        let replies = vec![r#"{"status":"error","error_code":"X"}"#.to_string()];
        let v: serde_json::Value = serde_json::from_str(&multi_page_reply(&urls, replies, 0)).unwrap();
        assert_eq!(v["error_code"], "SCRAPE_ALL_FAILED");
        assert_eq!(v["pages"][0]["error_code"], "X");
        assert_eq!(v["pages"][0]["url"], "https://a");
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
