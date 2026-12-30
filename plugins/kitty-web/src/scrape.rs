//! `lean_web_scrape` — Rust port of `kitty_docs_web.py`'s page scraper.
//!
//! The extraction stack is the one unavoidable substitution: `trafilatura`
//! has no Rust equivalent, so body extraction is `scraper`-based
//! boilerplate-stripping into a main-content subtree, then `htmd` to render
//! that subtree as Markdown. Everything downstream of extraction — block
//! splitting, link stripping, char capping, query filtering, the metadata
//! map and every error code/hint — is a faithful port, because that's what
//! the model's prompt-visible contract actually is.

use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::envelope::{error_response, success_response};
use crate::query_filter::{passages, rank};

pub const SCRAPE_MAX_CHARS_DEFAULT: usize = 12000;
/// What a scrape with a `query` returns: the best passages of the page.
const QUERY_MAX_PASSAGES: usize = 8;
const QUERY_MAX_CHARS_DEFAULT: usize = 6000;

/// Hard cap on a downloaded response body, HTML or PDF (audit #112): a
/// hostile or broken endpoint streaming gigabytes must not be buffered whole
/// into memory. 32 MiB is far above any real documentation page, and above
/// the PDF size `lean_pdf_read_text` accepts anyway.
pub const SCRAPE_MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

/// Redirect hops followed before giving up — mirrors reqwest's built-in
/// default (10), which the custom SSRF redirect policy replaces (a custom
/// policy does not inherit the cap).
const MAX_REDIRECTS: usize = 10;

/// Windows device basenames (compared case-insensitively, up to the first
/// dot): a file whose stem is one of these is not a file at all on Windows.
const WINDOWS_RESERVED_STEMS: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// A complete, current-looking UA string. The Python original's note applies
/// verbatim: a truncated UA ending at `AppleWebKit/537.36` with no
/// `(KHTML, like Gecko) Chrome/... Safari/...` tail is a shape several WAFs
/// fingerprint directly as non-browser traffic, and an avoidable cause of
/// 403s. Also reused by `search::ddg_query`.
pub const SCRAPE_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
     (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36";

/// Splits markdown on blank-line boundaries, keeping a fenced code block
/// intact even if it contains a blank line (a naive `\n\n` split would
/// otherwise slice through an open ``` fence and reassemble it as two
/// separate, malformed "paragraphs").
pub fn split_markdown_blocks(text: &str) -> Vec<String> {
    use std::sync::OnceLock;
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(r"\n{3,}").expect("static regex is valid"));

    let normalized = re.replace_all(text.trim(), "\n\n").into_owned();
    let mut blocks: Vec<String> = Vec::new();
    let mut buffer: Vec<String> = Vec::new();
    let mut fence_open = false;

    for block in normalized.split("\n\n") {
        buffer.push(block.to_string());
        if block.matches("```").count() % 2 == 1 {
            fence_open = !fence_open;
        }
        if !fence_open {
            blocks.push(buffer.join("\n\n"));
            buffer.clear();
        }
    }
    if !buffer.is_empty() {
        blocks.push(buffer.join("\n\n"));
    }

    blocks
        .into_iter()
        .map(|b| b.trim().to_string())
        .filter(|b| !b.is_empty())
        .collect()
}

/// `[label](url)` -> `label`, but leaves fenced code blocks untouched so a
/// URL inside a code sample is never rewritten.
pub fn strip_markdown_links(text: &str) -> String {
    use std::sync::OnceLock;
    static FENCE: OnceLock<regex::Regex> = OnceLock::new();
    static LINK: OnceLock<regex::Regex> = OnceLock::new();
    let fence =
        FENCE.get_or_init(|| regex::Regex::new(r"(?s)```.*?```").expect("static regex is valid"));
    let link = LINK.get_or_init(|| {
        regex::Regex::new(r"\[([^\]]+)\]\([^\)]+\)").expect("static regex is valid")
    });

    let mut out = String::with_capacity(text.len());
    let mut last = 0usize;
    for m in fence.find_iter(text) {
        out.push_str(&link.replace_all(&text[last..m.start()], "$1"));
        out.push_str(m.as_str());
        last = m.end();
    }
    out.push_str(&link.replace_all(&text[last..], "$1"));
    out
}

/// Greedily takes whole blocks up to `cap` characters, never cutting
/// mid-block (mid-table, mid-heading) except when a single block alone
/// already exceeds the cap, in which case that one block is truncated so the
/// tool still returns *something* rather than nothing.
pub fn cap_blocks_by_chars(blocks: &[String], cap: usize) -> (String, usize) {
    if blocks.is_empty() {
        return (String::new(), 0);
    }
    if blocks[0].chars().count() > cap {
        return (blocks[0].chars().take(cap).collect(), 1);
    }
    let mut selected: Vec<&String> = Vec::new();
    let mut running = 0usize;
    for b in blocks {
        let block_len = b.chars().count() + if selected.is_empty() { 0 } else { 2 };
        if !selected.is_empty() && running + block_len > cap {
            break;
        }
        selected.push(b);
        running += block_len;
    }
    let n = selected.len();
    (
        selected
            .into_iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join("\n\n"),
        n,
    )
}

/// Best-effort Markdown -> plain-text renderer backing `output_format="text"`.
///
/// The Python original handed this choice to `trafilatura.extract(...,
/// output_format=...)`, which has no Rust equivalent (the same reason `htmd`
/// stands in for it here), so this is the domestic twin of that substitution:
/// it strips the common Markdown syntax `htmd` emits — headings, blockquotes,
/// emphasis, inline/code fences, lists, links, tables, thematic breaks — down
/// to readable prose. Deterministic and intentionally tolerant: an
/// unhandled construct is left as-is rather than erroring.
pub fn markdown_to_text(md: &str) -> String {
    use std::sync::OnceLock;
    static LINK: OnceLock<regex::Regex> = OnceLock::new();
    static EMPH: OnceLock<regex::Regex> = OnceLock::new();
    let link = LINK.get_or_init(|| {
        regex::Regex::new(r"\[([^\]]+)\]\([^\)]+\)").expect("static regex is valid")
    });
    // Emphasis markers (`**`/`__`/inline-code backticks/single `*`/`_`) are
    // pure formatting the text mode wants gone entirely.
    let emph = EMPH.get_or_init(|| regex::Regex::new(r"[*_`]").expect("static regex is valid"));

    let mut out = String::new();
    for line in md.lines() {
        let t = line.trim();
        if t.is_empty() {
            out.push('\n');
            continue;
        }
        // Fences and thematic/table separators carry no prose.
        if t.starts_with("```") || t == "---" || t == "===" || t.contains("|---") {
            out.push('\n');
            continue;
        }
        // Headings / blockquotes: strip the leading marker(s).
        let mut content: &str = t;
        while content.starts_with('#') || content.starts_with('>') {
            content = &content[1..];
        }
        let content = content.trim_start();
        // List items and ordered "N." markers become plain "- " lines.
        let content: &str = content
            .strip_prefix("- ")
            .or_else(|| content.strip_prefix("* "))
            .or_else(|| content.strip_prefix("+ "))
            .or_else(|| strip_ordered_marker(content))
            .unwrap_or(content);
        // A table row "| a | b |" -> "a   b".
        let rendered = if content.starts_with('|') {
            content
                .trim_matches('|')
                .split('|')
                .map(str::trim)
                .filter(|c| !c.is_empty())
                .collect::<Vec<_>>()
                .join("   ")
        } else {
            content.to_string()
        };
        // Inline: links -> labels, then strip emphasis markers.
        let no_links = link.replace_all(&rendered, "$1").into_owned();
        let plain = emph.replace_all(&no_links, "").into_owned();
        if !plain.trim().is_empty() {
            out.push_str(plain.trim());
            out.push('\n');
        }
    }
    out
}

fn strip_ordered_marker(s: &str) -> Option<&str> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    bytes
        .get(i)
        .filter(|b| **b == b'.')
        .map(|_| s[i + 1..].trim_start())
}

/// Metadata a scrape reports alongside the body.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct PageMeta {
    pub title: Option<String>,
    pub sitename: Option<String>,
    pub date: Option<String>,
}

/// Tags that never contain article prose. Removed before extraction so
/// navigation, cookie banners and script bodies can't end up in the Markdown
/// — this is the boilerplate-stripping half of what `trafilatura` does.
const BOILERPLATE_TAGS: [&str; 12] = [
    "script", "style", "noscript", "nav", "header", "footer", "aside", "form", "svg", "iframe",
    "template", "button",
];

/// Content roots tried in order — the first one present wins, mirroring
/// `trafilatura`'s preference for a semantic main-content container over the
/// whole `<body>`. Falling through to `body` is the recall-favoring default
/// the Python docstring describes.
const CONTENT_SELECTORS: [&str; 6] = [
    "article",
    "main",
    "[role=main]",
    "#content",
    ".content",
    "body",
];

/// Extracts `(markdown_body, metadata)` from an HTML document.
///
/// Returns `None` when nothing usable is found, which the caller turns into
/// `SCRAPE_EMPTY` — the same contract `trafilatura.extract` returning `None`
/// had.
///
/// `favor_precision` narrows the accepted content roots (dropping the
/// `body`-wide fallback), matching the Python parameter's documented intent:
/// the default favors *recall*, because documentation/API-reference pages
/// often lose sidebars and short definition blocks under precision mode.
pub fn extract_markdown(
    html: &str,
    favor_precision: bool,
    include_links: bool,
) -> Option<(String, PageMeta)> {
    use scraper::{Html, Selector};

    let document = Html::parse_document(html);
    let meta = extract_metadata(&document);

    // `scraper` gives an immutable DOM, so boilerplate is removed by
    // collecting the ids of unwanted subtrees and skipping them during
    // serialization rather than by mutating the tree.
    let mut excluded: std::collections::HashSet<ego_tree::NodeId> =
        std::collections::HashSet::new();
    for tag in BOILERPLATE_TAGS {
        if let Ok(sel) = Selector::parse(tag) {
            for el in document.select(&sel) {
                collect_subtree(el, &mut excluded);
            }
        }
    }

    let roots: &[&str] = if favor_precision {
        &CONTENT_SELECTORS[..CONTENT_SELECTORS.len() - 1]
    } else {
        &CONTENT_SELECTORS
    };

    // Within a selector the element with the most visible text wins: the
    // first `<article>` on a page is as often a related-story card as the
    // story. A root that comes out thin does not end the search either — the
    // next, wider selector is tried, and the fullest result kept.
    let visible_len = |el: scraper::ElementRef| -> usize {
        el.descendants()
            .filter(|n| !excluded.contains(&n.id()))
            .filter_map(|n| n.value().as_text().map(|t| t.trim().len()))
            .sum()
    };
    let mut best: Option<(String, usize)> = None;
    for candidate in roots {
        let Ok(sel) = Selector::parse(candidate) else {
            continue;
        };
        let Some(root) = document
            .select(&sel)
            .filter(|el| !excluded.contains(&el.id()))
            .max_by_key(|el| visible_len(*el))
        else {
            continue;
        };
        let cleaned_html = serialize_without(root, &excluded);
        let converter = htmd::HtmlToMarkdown::builder()
            .skip_tags(vec!["script", "style", "noscript"])
            .build();
        let Ok(md) = converter.convert(&cleaned_html) else {
            continue;
        };
        let md = md.trim();
        if md.is_empty() {
            continue;
        }
        let md = if include_links {
            md.to_string()
        } else {
            strip_markdown_links(md)
        };
        let len = markdown_to_text(&md).chars().count();
        if len >= crate::embedded::THIN_TEXT_CHARS {
            return Some((md, meta));
        }
        if best.as_ref().is_none_or(|(_, b)| len > *b) {
            best = Some((md, len));
        }
    }
    best.map(|(md, _)| (md, meta))
}

/// The page's content as Markdown, with where it came from: `html` (the
/// DOM extraction above), or — when that is empty or thin — the page's
/// embedded data (`json-ld`, `noscript`, `script-data`; see `embedded.rs`)
/// if that carries clearly more.
pub fn extract_page(
    html: &str,
    favor_precision: bool,
    include_links: bool,
) -> Option<(String, PageMeta, &'static str)> {
    use crate::embedded::{extract_embedded, plain_len, THIN_TEXT_CHARS};

    let dom = extract_markdown(html, favor_precision, include_links);
    let dom_len = dom.as_ref().map_or(0, |(md, _)| plain_len(md));
    if dom_len >= THIN_TEXT_CHARS {
        return dom.map(|(md, meta)| (md, meta, "html"));
    }
    if let Some(found) = extract_embedded(html, include_links) {
        if plain_len(&found.markdown) > dom_len.saturating_mul(2) {
            let meta = match dom {
                Some((_, meta)) => meta,
                None => extract_metadata(&scraper::Html::parse_document(html)),
            };
            return Some((found.markdown, meta, found.source));
        }
    }
    dom.map(|(md, meta)| (md, meta, "html"))
}

fn collect_subtree(el: scraper::ElementRef, out: &mut std::collections::HashSet<ego_tree::NodeId>) {
    out.insert(el.id());
    for descendant in el.descendants() {
        out.insert(descendant.id());
    }
}

/// Hard cap on element nesting depth serialized (audit #113). Real pages
/// nest a few dozen levels at most; past this the subtree is clipped rather
/// than letting a hostile DOM balloon the output — or, with the old
/// recursive walk, the call stack.
const MAX_SERIALIZE_DEPTH: usize = 1_000;

/// Re-serializes an element's subtree, skipping excluded nodes. Attributes
/// are preserved for the tags `htmd` needs them on (`a[href]`, `img[alt]`),
/// which is why this can't just be a text dump.
///
/// Iterative, with an explicit work stack: the recursive `serialize_node`
/// this replaces overflowed the call stack (an uncatchable process abort)
/// on a ~10k-deep DOM.
fn serialize_without(
    root: scraper::ElementRef,
    excluded: &std::collections::HashSet<ego_tree::NodeId>,
) -> String {
    enum Frame<'a> {
        Enter(ego_tree::NodeRef<'a, scraper::Node>, usize),
        Close(String),
    }

    let mut out = String::new();
    let mut stack: Vec<Frame> = vec![Frame::Enter(*root, 0)];
    while let Some(frame) = stack.pop() {
        match frame {
            Frame::Enter(node, depth) => {
                if excluded.contains(&node.id()) {
                    continue;
                }
                match node.value() {
                    scraper::Node::Text(t) => {
                        // Escaping matters: raw `<` in text would otherwise
                        // re-parse as markup on htmd's side.
                        for ch in t.chars() {
                            match ch {
                                '<' => out.push_str("&lt;"),
                                '>' => out.push_str("&gt;"),
                                '&' => out.push_str("&amp;"),
                                c => out.push(c),
                            }
                        }
                    }
                    scraper::Node::Element(el) => {
                        let name = el.name();
                        out.push('<');
                        out.push_str(name);
                        for (attr, value) in el.attrs() {
                            if matches!(attr, "href" | "src" | "alt" | "title") {
                                out.push(' ');
                                out.push_str(attr);
                                out.push_str("=\"");
                                for ch in value.chars() {
                                    match ch {
                                        '"' => out.push_str("&quot;"),
                                        '&' => out.push_str("&amp;"),
                                        c => out.push(c),
                                    }
                                }
                                out.push('"');
                            }
                        }
                        out.push('>');
                        stack.push(Frame::Close(name.to_string()));
                        if depth < MAX_SERIALIZE_DEPTH {
                            // Reversed so children serialize in document order.
                            let children: Vec<_> = node.children().collect();
                            stack.extend(
                                children
                                    .into_iter()
                                    .rev()
                                    .map(|c| Frame::Enter(c, depth + 1)),
                            );
                        }
                    }
                    _ => {
                        if depth < MAX_SERIALIZE_DEPTH {
                            let children: Vec<_> = node.children().collect();
                            stack.extend(
                                children
                                    .into_iter()
                                    .rev()
                                    .map(|c| Frame::Enter(c, depth + 1)),
                            );
                        }
                    }
                }
            }
            Frame::Close(name) => {
                out.push_str("</");
                out.push_str(&name);
                out.push('>');
            }
        }
    }
    out
}

fn extract_metadata(document: &scraper::Html) -> PageMeta {
    use scraper::Selector;

    let meta_content = |selector: &str| -> Option<String> {
        let sel = Selector::parse(selector).ok()?;
        let el = document.select(&sel).next()?;
        el.value()
            .attr("content")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };

    let title = meta_content(r#"meta[property="og:title"]"#).or_else(|| {
        let sel = Selector::parse("title").ok()?;
        let el = document.select(&sel).next()?;
        let text = el.text().collect::<String>().trim().to_string();
        (!text.is_empty()).then_some(text)
    });

    let sitename = meta_content(r#"meta[property="og:site_name"]"#);
    let date = meta_content(r#"meta[property="article:published_time"]"#)
        .or_else(|| meta_content(r#"meta[name="date"]"#))
        .or_else(|| meta_content(r#"meta[itemprop="datePublished"]"#));

    PageMeta {
        title,
        sitename,
        date,
    }
}

/// What a saveable non-HTML response is, once classified: the extension its
/// cache file gets, and the tool the model should reach for next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DownloadKind {
    /// Canonical extension for the cached file. The kitty-tools readers
    /// dispatch on extension, so this is what makes the handoff work.
    pub ext: &'static str,
    /// Prompt-visible instruction naming the reader to call on `cached_path`.
    pub hint: &'static str,
}

/// Hints, deduplicated so the same wording can't drift between the two
/// lookup tables below.
const HINT_PDF: &str = "Use lean_pdf_read_text or lean_pdf_read_outline on the cached_path above.";
const HINT_WORD: &str =
    "Use lean_word_read_text or lean_word_read_outline on the cached_path above.";
const HINT_EXCEL: &str =
    "Use lean_excel_inspect on the cached_path above, then lean_excel_read_rows.";
const HINT_TEXT: &str = "Use lean_file_read on the cached_path above.";

/// Extensions this tool will save rather than refuse, and what to do with
/// each.
///
/// The list is an allowlist and stays one deliberately. Every entry is inert
/// data that some bundled reader can open: documents, spreadsheets, and plain
/// text formats. Archives, executables, installers, disk images and media are
/// **not** here — not because the download itself would run anything, but
/// because nothing downstream can read them, so saving one only leaves an
/// unusable file on the user's disk. Anything unlisted still gets the
/// `SCRAPE_UNSUPPORTED_CONTENT_TYPE` refusal it always did.
// (extension as it may appear in a URL, canonical extension for the cache
// file, hint). A flat tuple rather than a struct literal per row purely so the
// table stays one line per entry under rustfmt.
const DOWNLOADABLE_EXTS: &[(&str, &str, &str)] = &[
    ("pdf", "pdf", HINT_PDF),
    ("docx", "docx", HINT_WORD),
    ("xlsx", "xlsx", HINT_EXCEL),
    ("xlsm", "xlsm", HINT_EXCEL),
    ("xls", "xls", HINT_EXCEL),
    ("csv", "csv", HINT_TEXT),
    ("tsv", "tsv", HINT_TEXT),
    ("txt", "txt", HINT_TEXT),
    ("text", "txt", HINT_TEXT),
    ("md", "md", HINT_TEXT),
    ("markdown", "md", HINT_TEXT),
    ("rst", "rst", HINT_TEXT),
    ("json", "json", HINT_TEXT),
    ("jsonl", "jsonl", HINT_TEXT),
    ("ndjson", "ndjson", HINT_TEXT),
    ("xml", "xml", HINT_TEXT),
    ("yaml", "yaml", HINT_TEXT),
    ("yml", "yml", HINT_TEXT),
    ("toml", "toml", HINT_TEXT),
    ("ini", "ini", HINT_TEXT),
    ("log", "log", HINT_TEXT),
    ("srt", "srt", HINT_TEXT),
    ("vtt", "vtt", HINT_TEXT),
];
/// Content types mapped to the same set. Consulted *before* the URL
/// extension, because the server is the authority on what it just sent and
/// plenty of these URLs carry no extension at all (a REST endpoint returning
/// `application/json`, a raw-file service returning `text/plain`).
const DOWNLOADABLE_CONTENT_TYPES: &[(&str, &str)] = &[
    ("application/pdf", "pdf"),
    (
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "docx",
    ),
    (
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "xlsx",
    ),
    ("application/vnd.ms-excel", "xls"),
    ("application/json", "json"),
    ("text/json", "json"),
    ("application/ld+json", "json"),
    ("application/x-ndjson", "ndjson"),
    ("text/csv", "csv"),
    ("text/tab-separated-values", "tsv"),
    ("text/markdown", "md"),
    ("text/x-markdown", "md"),
    ("application/xml", "xml"),
    ("text/xml", "xml"),
    ("application/yaml", "yaml"),
    ("application/x-yaml", "yaml"),
    ("text/yaml", "yaml"),
    ("text/plain", "txt"),
];

fn kind_for_ext(ext: &str) -> Option<DownloadKind> {
    let ext = ext.to_lowercase();
    DOWNLOADABLE_EXTS
        .iter()
        .find(|(e, _, _)| *e == ext)
        .map(|(_, canonical, hint)| DownloadKind {
            ext: canonical,
            hint,
        })
}

/// The URL's trailing extension, if it has one. Read from the query- and
/// fragment-stripped URL, so `?download=1` doesn't hide it.
fn url_extension(stripped_url: &str) -> Option<String> {
    let tail = stripped_url.rsplit('/').next().unwrap_or("");
    let (_, ext) = tail.rsplit_once('.')?;
    if ext.is_empty() || ext.len() > 10 || !ext.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    Some(ext.to_lowercase())
}

/// Decide whether this response is a document to save rather than a page to
/// scrape.
///
/// Before this existed the tool special-cased exactly one type: PDF. Every
/// other non-HTML response — a `.docx` linked from a page, a raw `.json` API
/// reply, a `.csv` export, a `text/plain` README — was refused with
/// `SCRAPE_UNSUPPORTED_CONTENT_TYPE` and a hint that the tool "extracts
/// article/documentation body text from HTML pages only", which told the model
/// nothing it could act on. The file was reachable and readable; there was
/// simply no route from the fetch to the reader.
///
/// Content-type wins over the extension when it maps, since the server knows
/// what it sent. An unmapped or generic content-type (`application/
/// octet-stream`, or none at all) falls back to the URL's extension — that
/// fallback is what the old `looks_like_pdf` check did, generalized.
/// HTML/XHTML is never treated as a download, whatever the URL says, so a
/// `.md` path that actually renders a web page still gets scraped.
pub fn download_kind(stripped_url: &str, content_type: &str) -> Option<DownloadKind> {
    if content_type.starts_with("text/html") || content_type.starts_with("application/xhtml") {
        return None;
    }
    if let Some((_, ext)) = DOWNLOADABLE_CONTENT_TYPES
        .iter()
        .find(|(ct, _)| *ct == content_type)
    {
        return kind_for_ext(ext);
    }
    url_extension(stripped_url).and_then(|e| kind_for_ext(&e))
}

/// The name a downloaded document is actually cached under.
///
/// `pdf_filename_for` alone is not enough: it derives the name from the URL's
/// *last path segment*, so `https://a.com/docs/report.pdf` and
/// `https://b.com/2024/report.pdf` both became `report.pdf` and silently
/// overwrote each other in a cache directory shared across every scrape (and
/// with `kitty-tools`' `lean_cache_view`). A model that scraped two papers and
/// then read them back got the same one twice, with nothing to indicate it.
///
/// Prefixing a digest of the full URL makes the name unique per source while
/// keeping the readable tail, so the directory is still browsable by a human.
/// It also makes a Windows reserved device stem unreachable by construction —
/// `CON.pdf` becomes `<digest>-CON_.pdf` — though `pdf_filename_for` keeps its
/// own guard for that (audit #125), since it is the function whose output a
/// human reads.
fn download_cache_filename_for(full_url: &str, ext: &str) -> String {
    use std::hash::{DefaultHasher, Hash, Hasher};
    // Hash the full URL without `#fragment` so distinct query parameters
    // (e.g. `?doc=1` vs `?doc=2`) never collide on the same cached file, while
    // keeping the human-readable filename derived from the stripped URL.
    let key = full_url.split('#').next().unwrap_or(full_url);
    let stripped = key.split('?').next().unwrap_or(key);
    let mut hasher = DefaultHasher::new();
    key.hash(&mut hasher);
    // Not a security boundary — this only has to separate distinct URLs from
    // one another inside one cache directory. Stability across Rust releases
    // is not required either: the absolute `cached_path` is handed back to the
    // caller directly, so nothing looks a cache entry up by name later.
    format!(
        "{:016x}-{}",
        hasher.finish(),
        download_filename_for(stripped, ext)
    )
}

/// Filename sanitization for a downloaded PDF, matching Python's
/// `re.sub(r"[^\w.\-]", "_", ...)`.
fn download_filename_for(stripped_url: &str, ext: &str) -> String {
    use std::sync::OnceLock;
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(r"[^\w.\-]").expect("static regex is valid"));

    let tail = stripped_url.rsplit('/').next().unwrap_or("");
    let fallback = format!("downloaded.{ext}");
    let tail = if tail.is_empty() { &fallback } else { tail };
    let mut name = re.replace_all(tail, "_").into_owned();
    // Cap filename stem length so `<16-hex>-<tail>.<ext>` inside a chat cache
    // folder stays safely below Windows MAX_PATH (260) and NTFS 255 bytes.
    let suffix = format!(".{}", ext.to_lowercase());
    let max_stem = 80usize;
    let stem = name
        .strip_suffix(&suffix)
        .or_else(|| {
            let nl = name.len();
            if nl >= suffix.len() && name[nl - suffix.len()..].eq_ignore_ascii_case(&suffix) {
                Some(&name[..nl - suffix.len()])
            } else {
                None
            }
        })
        .unwrap_or(&name);
    if stem.chars().count() > max_stem {
        let short: String = stem.chars().take(max_stem).collect();
        name = format!("{short}{suffix}");
    } else if !name.to_lowercase().ends_with(&suffix) {
        name.push_str(&suffix);
    }
    // Windows reserved device names (audit #125): `CON.pdf` is the console,
    // not a file, and writing it fails with a confusing error. Windows
    // reserves the stem up to the first dot, so that is the segment checked.
    let first_segment = name.split('.').next().unwrap_or("");
    if WINDOWS_RESERVED_STEMS.contains(&first_segment.to_uppercase().as_str()) {
        name = format!("{first_segment}_{}", &name[first_segment.len()..]);
    }
    name
}

/// Same cache directory the Python tools use — see `paths::cache_dir`, which
/// owns the resolution (and the `KITTY_PLUGIN_HOME` override that makes it
/// writable on Android).
use crate::paths::cache_dir;

/// Why a response-body read failed: the stream crossed the byte cap, or the
/// transport did.
#[derive(Debug)]
pub enum BodyReadError {
    TooLarge,
    Network(reqwest::Error),
}

/// Reads a response body with a hard byte ceiling (audit #112): a
/// `Content-Length` pre-check rejects obvious oversize up front, and the
/// streaming accumulation caps the actual bytes — a lied-about or missing
/// header can't sneak a huge body past. `chunk()` rather than
/// `bytes_stream()` so this builds without reqwest's `stream` feature.
pub async fn read_body_capped(
    mut response: reqwest::Response,
    cap: usize,
) -> Result<Vec<u8>, BodyReadError> {
    if let Some(len) = response.content_length() {
        if len > cap as u64 {
            return Err(BodyReadError::TooLarge);
        }
    }
    let mut buf = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if buf.len() + chunk.len() > cap {
                    return Err(BodyReadError::TooLarge);
                }
                buf.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(e) => return Err(BodyReadError::Network(e)),
        }
    }
    Ok(buf)
}

/// The `SCRAPE_BLOCKED_URL` verdict, shared by the initial-URL rejection and
/// a redirect-hop rejection (audit #109).
fn ssrf_blocked(reason: &str) -> String {
    error_response(
        "SCRAPE_BLOCKED_URL",
        "The URL was rejected by the scraper's fetch policy.",
        Some(reason),
        Some(
            "Only public http/https URLs can be scraped — no loopback, private, link-local, \
             or reserved addresses, and no non-http(s) schemes.",
        ),
    )
}

/// How a scrape is to be rendered — the tool's parameters past the URL.
#[derive(Debug, Clone)]
pub struct ScrapeOpts {
    pub query: Option<String>,
    pub output_format: String,
    pub offset: usize,
    pub max_chars: Option<usize>,
    pub include_links: bool,
    pub favor_precision: bool,
}

/// The whole call's time budget. The engine gives an MCP tool call 30 s;
/// the fallbacks (alternate versions, the archive) only run in whatever is
/// left of this after the page itself, so a slow site never turns into a
/// tool timeout.
const SCRAPE_BUDGET: Duration = Duration::from_secs(27);

/// Per-request cap for a fallback fetch, and the least time worth starting
/// one with.
const FALLBACK_TIMEOUT: Duration = Duration::from_secs(10);
const FALLBACK_MIN: Duration = Duration::from_secs(3);

/// How long the page itself gets to start answering. Past this the archive
/// is tried with what remains of the budget, instead of the whole call
/// waiting out the client's 30 s and leaving nothing for a fallback. Only
/// the response's arrival is bounded here; a large document already
/// arriving keeps the client's own timeout for its body.
const PAGE_RESPONSE_TIMEOUT: Duration = Duration::from_secs(15);

/// `<meta http-equiv="refresh">` redirects followed, at most.
const MAX_REFRESH_HOPS: usize = 2;

/// The longest a busy site's own "try again in" is waited for, and how long
/// one that names no time is given.
const RETRY_WAIT_MAX: Duration = Duration::from_secs(5);
const RETRY_WAIT_DEFAULT: Duration = Duration::from_secs(2);

/// How long to wait before asking a site that said it is busy once more, or
/// `None` when it is not worth it.
fn retry_wait(response: &reqwest::Response) -> Option<Duration> {
    if !matches!(response.status().as_u16(), 429 | 502 | 503 | 504) {
        return None;
    }
    let asked = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse().ok())
        .map(Duration::from_secs);
    Some(asked.unwrap_or(RETRY_WAIT_DEFAULT)).filter(|w| *w <= RETRY_WAIT_MAX)
}

/// `url` without what tends to come along when it is copied out of text: a
/// closing bracket, quote or full stop, and tracking parameters. `None` when
/// there is nothing to take off.
fn tidied_url(url: &str) -> Option<String> {
    let mut cut = url.trim();
    while let Some(last) = cut.chars().last() {
        let stray = match last {
            '.' | ',' | ';' | ':' | '!' | '"' | '\'' | '>' | '*' | '`' | ']' | '\u{2019}'
            | '\u{201d}' => true,
            ')' => cut.matches(')').count() > cut.matches('(').count(),
            _ => false,
        };
        if !stray {
            break;
        }
        cut = &cut[..cut.len() - last.len_utf8()];
    }
    let tidy = crate::search::strip_tracking_params(cut);
    let same = |a: &str, b: &str| match (url::Url::parse(a), url::Url::parse(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => true,
    };
    (!same(&tidy, url)).then_some(tidy)
}

/// Addresses that could not be read lately, so they are not offered again.
fn unreadable(url: &str, add: bool) -> bool {
    use std::sync::{Mutex, OnceLock};
    static SEEN: OnceLock<Mutex<std::collections::VecDeque<String>>> = OnceLock::new();
    let key = crate::search::normalize_url_key(url);
    let Ok(mut seen) = SEEN.get_or_init(Default::default).lock() else {
        return false;
    };
    let known = seen.contains(&key);
    if add && !known {
        if seen.len() >= 256 {
            seen.pop_front();
        }
        seen.push_back(key);
    }
    known
}

/// Add to a failed read what the chat's searches already hold: the text a
/// search engine returned of the page, and other results to read instead.
/// Without them a failure cost a whole model step to work out what to try.
fn with_leads(envelope: String, url: &str) -> String {
    let usable = matches!(
        error_code(&envelope).as_deref(),
        Some(
            "SCRAPE_HTTP_ERROR"
                | "SCRAPE_TIMEOUT"
                | "SCRAPE_NETWORK_ERROR"
                | "SCRAPE_EMPTY"
                | "SCRAPE_CHALLENGE"
                | "SCRAPE_ERROR_PAGE"
                | "SCRAPE_PAYWALL"
        )
    );
    if !usable {
        return envelope;
    }
    unreadable(url, true);
    let leads = crate::search::leads(url, |u| unreadable(u, false));
    add_leads(envelope, leads)
}

fn add_leads(envelope: String, leads: crate::search::Leads) -> String {
    if leads.excerpt.is_none() && leads.others.is_empty() {
        return envelope;
    }
    let Ok(Value::Object(mut v)) = serde_json::from_str::<Value>(&envelope) else {
        return envelope;
    };
    let mut hint: Vec<&str> = Vec::new();
    if let Some(excerpt) = leads.excerpt {
        v.insert("search_excerpt".into(), json!(excerpt));
        hint.push(
            "search_excerpt is what the search engine returned of this page: cite it as an \
             excerpt, not as the whole page.",
        );
    }
    if !leads.others.is_empty() {
        let others: Vec<Value> = leads
            .others
            .iter()
            .map(|(title, url)| json!({"title": title, "url": url}))
            .collect();
        v.insert("other_results".into(), json!(others));
        hint.push("Read one of other_results (from your searches) instead.");
    }
    // The advice about guessed addresses stands; the general advice gives way.
    let before = v.get("hint").and_then(Value::as_str).unwrap_or("");
    let keep = before.contains("stop guessing").then_some(before);
    let hint = keep.into_iter().chain(hint).collect::<Vec<_>>().join(" ");
    v.insert("hint".into(), json!(hint));
    Value::Object(v).to_string()
}

#[allow(clippy::too_many_arguments)]
pub async fn web_scrape(
    url: &str,
    query: Option<&str>,
    output_format: &str,
    offset: usize,
    max_chars: Option<usize>,
    include_links: bool,
    favor_precision: bool,
) -> String {
    let out = read_page(
        url,
        query,
        output_format,
        offset,
        max_chars,
        include_links,
        favor_precision,
    )
    .await;
    let out = keep_whole_page(out, url, include_links, favor_precision).await;
    with_leads(out, url)
}

/// Where [`render_scrape_result`] leaves the whole text of a page its reply
/// cuts short, for [`keep_whole_page`] to take out again.
const WHOLE_PAGE: &str = "_whole_page";

/// Save the whole text of a page the reply only begins, in the chat's
/// downloads, and say where: a session with `doc_open` can then find and read
/// the rest without fetching the page again. Done here, once the reply to
/// give is settled, rather than for every version of the page tried on the
/// way. A page that cannot be saved is answered as it always was.
async fn keep_whole_page(
    envelope: String,
    url: &str,
    include_links: bool,
    favor_precision: bool,
) -> String {
    if !crate::config::current().docs {
        return envelope;
    }
    let Ok(mut v) = serde_json::from_str::<Value>(&envelope) else {
        return envelope;
    };
    let Some(Value::String(whole)) = v
        .get_mut("metadata")
        .and_then(Value::as_object_mut)
        .and_then(|m| m.shift_remove(WHOLE_PAGE))
    else {
        return envelope;
    };
    let source = v["metadata"]["final_url"]
        .as_str()
        .unwrap_or(url)
        .to_string();
    let title = v["metadata"]["title"].as_str().map(str::to_string);
    let saved = crate::config::spawn_blocking(move || {
        let dir = cache_dir();
        std::fs::create_dir_all(&dir)?;
        let file = dir.join(page_filename_for(&source, include_links, favor_precision));
        // Only when it differs: a document's id comes from its file's time,
        // so writing the same text again would break an id already given.
        if std::fs::read(&file).is_ok_and(|old| old == whole.as_bytes()) {
            return Ok(file);
        }
        write_bytes_atomic(&file, whole.as_bytes())?;
        if let Some(sources) = crate::paths::download_sources_file() {
            crate::paths::log_download_source(&sources, &file, &source, title.as_deref());
        }
        Ok::<_, std::io::Error>(file)
    })
    .await;
    if let Ok(Ok(file)) = saved {
        v["metadata"]["saved_path"] = json!(file.to_string_lossy());
        let note = "This is the start of the page. All of it is saved at metadata.saved_path: \
                    doc_open there maps its sections, then doc_find finds something in it and \
                    doc_read reads a part.";
        let message = match v["message"].as_str() {
            Some(m) if !m.is_empty() => format!("{m} {note}"),
            _ => note.to_string(),
        };
        v["message"] = json!(message);
    }
    serde_json::to_string(&v).unwrap_or(envelope)
}

/// What a downloaded document's reply adds when `doc_open` is offered and can
/// read the file.
fn doc_open_hint(ext: &str) -> &'static str {
    if crate::config::current().docs && matches!(ext, "pdf" | "docx" | "md" | "txt") {
        " Or doc_open on it, for a map of its sections."
    } else {
        ""
    }
}

/// A saved page's file name: a digest of its address and of the options that
/// change its text, then the address's own last part.
fn page_filename_for(url: &str, include_links: bool, favor_precision: bool) -> String {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let key = url.split('#').next().unwrap_or(url);
    let mut hasher = DefaultHasher::new();
    (key, include_links, favor_precision).hash(&mut hasher);
    let bare = key.split('?').next().unwrap_or(key).trim_end_matches('/');
    format!(
        "page-{:016x}-{}",
        hasher.finish(),
        download_filename_for(bare, "md")
    )
}

#[allow(clippy::too_many_arguments)]
async fn read_page(
    url: &str,
    query: Option<&str>,
    output_format: &str,
    offset: usize,
    max_chars: Option<usize>,
    include_links: bool,
    favor_precision: bool,
) -> String {
    let opts = ScrapeOpts {
        query: query.map(str::to_string),
        output_format: output_format.to_string(),
        offset,
        max_chars,
        include_links,
        favor_precision,
    };
    let deadline = tokio::time::Instant::now() + SCRAPE_BUDGET;

    // SSRF guard (audit #109): the URL is model-supplied, so the scheme and
    // the host's resolved IPs are validated before any request goes out, and
    // again on every redirect hop via the client's policy.
    if let Err(envelope) = check_target(url).await {
        return envelope;
    }
    let mut client = match scrape_client(false) {
        Ok(c) => c,
        Err(e) => {
            return error_response(
                "SCRAPE_NETWORK_ERROR",
                "Failed to build the HTTP client.",
                Some(&e),
                Some("Check host connectivity, or try a different URL."),
            );
        }
    };

    let mut sent = send_page(&client, url).await;
    // A site whose HTTP/2 endpoint fails outright still answers HTTP/1.1.
    if matches!(sent, Err(SendError::Network(_))) {
        if let Ok(h1) = scrape_client(true) {
            sent = send_page(&h1, url).await;
            client = h1;
        }
    }
    let response = match sent {
        Ok(r) => r,
        Err(SendError::Blocked(reason)) => return ssrf_blocked(&reason),
        Err(SendError::Timeout(detail)) => {
            let failed = error_response(
                "SCRAPE_TIMEOUT",
                "Request timed out.",
                Some(&format!("{url}: {detail}")),
                Some("The server is slow or unreachable. Try again or use lean_web_search for a similar page."),
            );
            return match from_archive(
                &client,
                url,
                &opts,
                deadline,
                "the live page did not answer in time",
            )
            .await
            {
                Some(archived) => archived,
                None => failed,
            };
        }
        Err(SendError::Network(detail)) => {
            let failed = error_response(
                "SCRAPE_NETWORK_ERROR",
                "Failed to communicate with the server.",
                Some(&format!("{url}: {detail}")),
                Some("Check host connectivity, or try a different URL."),
            );
            // A site that no longer resolves or answers may still be in the
            // archive.
            return match from_archive(
                &client,
                url,
                &opts,
                deadline,
                "the site could not be reached",
            )
            .await
            {
                Some(archived) => archived,
                None => failed,
            };
        }
    };

    let mut response = response;
    // A busy site gets one more try, when it asks for no more than a moment.
    if let Some(wait) = retry_wait(&response) {
        tokio::time::sleep(wait).await;
        if let Some(timeout) = fallback_timeout(deadline) {
            if let Ok(again) = send(&client, url, Some(timeout)).await {
                response = again;
            }
        }
    }
    // An address copied with the bracket or full stop after it.
    let tidied = matches!(response.status().as_u16(), 400 | 404 | 410)
        .then(|| tidied_url(url))
        .flatten();
    let mut url = url;
    if let (Some(tidy), Some(timeout)) = (&tidied, fallback_timeout(deadline)) {
        if check_target(tidy).await.is_ok() {
            if let Ok(found) = send(&client, tidy, Some(timeout)).await {
                if found.status().is_success() {
                    (response, url) = (found, tidy);
                }
            }
        }
    }

    let status = response.status();
    if !status.is_success() {
        // A 403/429/503 is often a bot challenge rather than a real refusal;
        // when the page check can tell, say so instead of a bare status.
        let failed = match check_failed_page(response, url).await {
            Some(checked) => checked,
            None => error_response(
                "SCRAPE_HTTP_ERROR",
                &format!("HTTP {} fetching URL.", status.as_u16()),
                Some(&format!("{url}: HTTP {status}")),
                Some(&match (status.as_u16() == 404)
                    .then(|| guessed_misses(url))
                    .flatten()
                {
                    Some((host, n)) => format!(
                        "{n} addresses on {host} in the last half hour returned 404. If you are \
                         constructing URLs by hand, stop guessing paths and use lean_web_search \
                         (\"site:{host}\" and what it is about) to find a working URL."
                    ),
                    None => "The page may be behind a login wall, blocked, or deleted. Try \
                             lean_web_search for an alternative source."
                        .to_string(),
                }),
            ),
        };
        // Gone, refused or broken: an archived copy is worth a look. A login
        // or paywall is not (401/402, or the page check said so) — that is
        // the publisher's access decision, not a fault.
        let archivable = matches!(status.as_u16(), 403 | 404 | 410 | 429 | 451 | 500..=599)
            && !matches!(error_code(&failed).as_deref(), Some("SCRAPE_PAYWALL"));
        if archivable {
            let why = format!("the live page answered HTTP {}", status.as_u16());
            if let Some(archived) = from_archive(&client, url, &opts, deadline, &why).await {
                return archived;
            }
        }
        return failed;
    }

    let (mut out, mut page) = read_response(response, url, &opts, None).await;

    // A stub that redirects with `<meta http-equiv="refresh">` (a download
    // page's "your file will start shortly", an old URL's forwarding page)
    // is followed when it gave nothing worth keeping itself.
    let mut final_status = status;
    let mut hops = 0;
    while let Some(target) = page.as_ref().and_then(|p| p.refresh.clone()) {
        if hops >= MAX_REFRESH_HOPS || !(error_code(&out).is_some() || thin_success(&out)) {
            break;
        }
        hops += 1;
        let Some(timeout) = fallback_timeout(deadline) else {
            break;
        };
        if check_target(&target).await.is_err() {
            break;
        }
        let Ok(next) = send(&client, &target, Some(timeout)).await else {
            break;
        };
        if !next.status().is_success() {
            break;
        }
        final_status = next.status();
        let (next_out, next_page) = read_response(next, url, &opts, None).await;
        if error_code(&next_out).is_some() && error_code(&out).is_none() {
            break;
        }
        out = mark_source(next_out, "meta_refresh", &target, None);
        page = next_page;
    }

    let Some(page) = page else {
        // A download, or a response that could not be read as a page.
        return out;
    };

    // A 202 with nothing in it is a bot check (AWS WAF and DuckDuckGo both
    // answer that way), not an empty page — say so, which also makes the
    // archive worth a try.
    if final_status.as_u16() == 202 && error_code(&out).as_deref() == Some("SCRAPE_EMPTY") {
        if let Some(challenge) = relabel(crate::decider::PageKind::Challenge, url) {
            out = challenge;
        }
    } else if opts.offset == 0 {
        out = check_rendered_page(out, url, &page.html_head).await;
    }

    // The page gave little or nothing: try a script-free version of the same
    // content, then (for a block or an error page) the archive.
    let code = error_code(&out);
    let fallback_worthy = matches!(
        code.as_deref(),
        Some("SCRAPE_EMPTY" | "SCRAPE_CHALLENGE" | "SCRAPE_ERROR_PAGE")
    ) || thin_success(&out);
    if fallback_worthy {
        let have = success_len(&out);
        if let Some(alt) = from_alternates(&client, url, &page.links, &opts, deadline, have).await {
            out = alt;
        } else if matches!(
            code.as_deref(),
            Some("SCRAPE_CHALLENGE" | "SCRAPE_ERROR_PAGE")
        ) {
            let why = if code.as_deref() == Some("SCRAPE_CHALLENGE") {
                "the live page answered with a bot check"
            } else {
                "the live page is an error page"
            };
            if let Some(archived) = from_archive(&client, url, &opts, deadline, why).await {
                out = archived;
            }
        }
    }

    if opts.offset == 0 {
        out = attach_documents(out, &page.links.documents);
    }
    out
}

/// The SSRF check on a URL about to be fetched, as the error envelope a
/// rejection becomes. `spawn_blocking` keeps the DNS lookup off the reactor.
async fn check_target(url: &str) -> Result<(), String> {
    let parsed = url::Url::parse(url).map_err(|e| {
        error_response(
            "SCRAPE_NETWORK_ERROR",
            "Failed to communicate with the server.",
            Some(&format!("invalid URL: {e}")),
            Some("Check the URL's spelling and scheme."),
        )
    })?;
    match crate::config::spawn_blocking(move || crate::ssrf::check_url(&parsed)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(reason)) => Err(ssrf_blocked(&reason)),
        Err(e) => Err(error_response(
            "SCRAPE_NETWORK_ERROR",
            "Failed to validate the URL.",
            Some(&e.to_string()),
            Some("Retry the request."),
        )),
    }
}

/// The scraper's HTTP client: every redirect hop re-validated against the
/// SSRF policy.
///
/// HTTP/2 is offered by default (several sites refuse an HTTP/1.1 client that
/// claims to be Chrome); `http1_only` is the retry for the few whose HTTP/2
/// endpoint fails outright.
fn scrape_client(http1_only: bool) -> Result<reqwest::Client, String> {
    let builder = reqwest::Client::builder();
    let builder = if http1_only {
        builder.http1_only()
    } else {
        builder
    };
    builder
        // One jar per client, and a client per call: cookies a site sets
        // while redirecting reach its next hop, and nothing outlives the call.
        .cookie_store(true)
        .timeout(Duration::from_secs(30))
        .connect_timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            // A custom policy does not inherit reqwest's 10-hop cap, so the
            // limit is re-imposed here. `>=`, matching `Policy::limited(n)`,
            // which errors once `previous().len() == n`: `>` allowed an
            // eleventh hop past a cap documented as ten.
            if attempt.previous().len() >= MAX_REDIRECTS {
                return attempt.error("too many redirects".to_string());
            }
            // Every hop is re-validated: a public page must not be able to
            // 302 the fetch to an internal address. The DNS lookup inside
            // `check_url` is blocking — unavoidable in this sync callback,
            // and bounded by the hop cap.
            match crate::ssrf::check_url(attempt.url()) {
                Ok(()) => attempt.follow(),
                Err(reason) => attempt.error(reason),
            }
        }))
        .build()
        .map_err(|e| e.to_string())
}

/// The page's own request: `send`, bounded by `PAGE_RESPONSE_TIMEOUT` until
/// the response starts.
async fn send_page(client: &reqwest::Client, url: &str) -> Result<reqwest::Response, SendError> {
    match tokio::time::timeout(PAGE_RESPONSE_TIMEOUT, send(client, url, None)).await {
        Ok(result) => result,
        Err(_) => Err(SendError::Timeout(format!(
            "no response within {} s",
            PAGE_RESPONSE_TIMEOUT.as_secs()
        ))),
    }
}

enum SendError {
    /// The redirect policy refused a hop (or the hop cap fired).
    Blocked(String),
    Timeout(String),
    Network(String),
}

/// GET `url` the way a browser would ask for a page. `timeout` overrides the
/// client's for one request (the fallbacks run on what is left of the
/// budget).
async fn send(
    client: &reqwest::Client,
    url: &str,
    timeout: Option<Duration>,
) -> Result<reqwest::Response, SendError> {
    let mut req = client
        .get(url)
        .header("User-Agent", SCRAPE_USER_AGENT)
        .header(
            "Accept",
            "text/html,application/xhtml+xml,application/xml;q=0.9,application/pdf;q=0.8,*/*;q=0.5",
        )
        .header("Accept-Language", "en-US,en;q=0.9");
    if let Some(t) = timeout {
        req = req.timeout(t);
    }
    req.send().await.map_err(|e| {
        if e.is_redirect() {
            SendError::Blocked(e.to_string())
        } else if e.is_timeout() {
            SendError::Timeout(e.to_string())
        } else {
            SendError::Network(e.to_string())
        }
    })
}

/// What a page read leaves for the steps after rendering.
struct PageRead {
    /// The opening of the HTML, for the page check.
    html_head: String,
    links: crate::discover::PageLinks,
    /// Where the page's `<meta http-equiv="refresh">` sends the reader.
    refresh: Option<String>,
}

/// Turn a successful response into the tool's envelope: a document is
/// downloaded to the cache; an HTML page is rendered (and its links
/// discovered, returned as `Some`). `url` is what the caller asked for — it
/// names the cached file and fills `metadata.url`. `link_base` resolves the
/// page's relative links when the response's own URL is the wrong base (an
/// archived snapshot's links belong to the original site).
async fn read_response(
    response: reqwest::Response,
    url: &str,
    opts: &ScrapeOpts,
    link_base: Option<&str>,
) -> (String, Option<PageRead>) {
    let stripped_url = url.split('?').next().unwrap_or(url);
    let stripped_url = stripped_url.split('#').next().unwrap_or(stripped_url);
    let final_url = response.url().to_string();
    let content_type_header = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let charset = crate::decode::header_charset(&content_type_header);
    let content_type = content_type_header
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_lowercase();

    // Generalized from a PDF-only special case — see `download_kind`. The
    // final URL counts too: a gate or download link that redirects to
    // `…/report.pdf` served as octet-stream is still a PDF.
    let final_stripped = final_url.split(['?', '#']).next().unwrap_or(&final_url);
    let kind = download_kind(stripped_url, &content_type).or_else(|| {
        if content_type.starts_with("text/html") || content_type.starts_with("application/xhtml") {
            None
        } else {
            download_kind(final_stripped, "")
        }
    });
    if let Some(kind) = kind {
        return (
            save_download(response, url, stripped_url, &content_type, kind).await,
            None,
        );
    }

    if !(content_type.starts_with("text/html") || content_type.starts_with("application/xhtml")) {
        let shown = if content_type.is_empty() {
            "unknown"
        } else {
            &content_type
        };
        return (
            error_response(
                "SCRAPE_UNSUPPORTED_CONTENT_TYPE",
                &format!("URL did not return an HTML page (Content-Type: {shown})."),
                Some(url),
                Some(
                    "This tool scrapes HTML pages, and downloads document/text types \
                     (pdf, docx, xlsx, csv, txt, md, json, xml, yaml) to the cache for \
                     the lean_*_read tools. This type is neither, so there is nothing \
                     that could read it — look for an HTML or document version instead.",
                ),
            ),
            None,
        );
    }

    let html = match read_body_capped(response, SCRAPE_MAX_BODY_BYTES).await {
        Ok(b) => crate::decode::decode_text(&b, charset.as_deref()),
        Err(BodyReadError::TooLarge) => {
            return (
                error_response(
                    "SCRAPE_TOO_LARGE",
                    &format!(
                        "The response body exceeded the {} MiB download cap.",
                        SCRAPE_MAX_BODY_BYTES / (1024 * 1024)
                    ),
                    Some(url),
                    Some("Fetch a smaller page, or page through a lighter endpoint."),
                ),
                None,
            );
        }
        Err(BodyReadError::Network(e)) => {
            return (
                error_response(
                    "SCRAPE_NETWORK_ERROR",
                    "Failed to read the response body.",
                    Some(&format!("{url}: {e}")),
                    Some("Check host connectivity, or try a different URL."),
                ),
                None,
            );
        }
    };

    // The page check reads only the opening of the body; keep that much
    // before the HTML moves to the blocking pool.
    let html_head: String = html.chars().take(PAGE_HEAD_CHARS).collect();

    // Extraction/serialization is CPU-bound DOM work — keep it off the
    // reactor (audit #113). Owned copies cross the thread boundary.
    let (url_owned, opts_owned) = (url.to_string(), opts.clone());
    let base = link_base.unwrap_or(&final_url).to_string();
    let rendered = crate::config::spawn_blocking(move || {
        let links = crate::discover::discover(&html, &base);
        let refresh = crate::discover::meta_refresh(&html, &final_url);
        let out = render_scrape_result(
            &html,
            &url_owned,
            &final_url,
            &content_type,
            opts_owned.query.as_deref(),
            &opts_owned.output_format,
            opts_owned.offset,
            opts_owned.max_chars,
            opts_owned.include_links,
            opts_owned.favor_precision,
        );
        (out, links, refresh)
    })
    .await;
    match rendered {
        Ok((out, links, refresh)) => (
            out,
            Some(PageRead {
                html_head,
                links,
                refresh,
            }),
        ),
        Err(e) => (
            error_response(
                "INTERNAL_PANIC",
                "An internal error occurred while processing this request.",
                Some(&e.to_string()),
                Some("Retry with a different URL; if this persists, the page's markup may be hitting a parser edge case."),
            ),
            None,
        ),
    }
}

/// Save a document response to the cache and say where it went.
async fn save_download(
    response: reqwest::Response,
    url: &str,
    _stripped_url: &str,
    content_type: &str,
    kind: DownloadKind,
) -> String {
    let bytes = match read_body_capped(response, SCRAPE_MAX_BODY_BYTES).await {
        Ok(b) => b,
        Err(BodyReadError::TooLarge) => {
            return error_response(
                "SCRAPE_TOO_LARGE",
                &format!(
                    "The response body exceeded the {} MiB download cap.",
                    SCRAPE_MAX_BODY_BYTES / (1024 * 1024)
                ),
                Some(url),
                Some(
                    "The file is larger than this tool will buffer; fetch a smaller \
                      artifact, or a paged/partial endpoint if the host offers one.",
                ),
            );
        }
        Err(BodyReadError::Network(e)) => {
            return error_response(
                "SCRAPE_NETWORK_ERROR",
                "Failed to download the response body.",
                Some(&format!("{url}: {e}")),
                Some("Check host connectivity, or try a different URL."),
            );
        }
    };
    let dir = cache_dir();
    if let Err(e) = std::fs::create_dir_all(&dir) {
        return error_response(
            "SCRAPE_NETWORK_ERROR",
            "Could not create the cache directory for the downloaded file.",
            Some(&e.to_string()),
            Some("Check filesystem permissions for the user cache directory."),
        );
    }
    let file_path = dir.join(download_cache_filename_for(url, kind.ext));
    if let Err(e) = std::fs::write(&file_path, &bytes) {
        return error_response(
            "SCRAPE_NETWORK_ERROR",
            "Could not write the downloaded file to cache.",
            Some(&e.to_string()),
            Some("Check filesystem permissions for the user cache directory."),
        );
    }
    if let Some(sources) = crate::paths::download_sources_file() {
        crate::paths::log_download_source(&sources, &file_path, url, None);
    }
    success_response(
        json!({
            "cached_path": file_path.to_string_lossy(),
            "url": url,
            "content_type": content_type,
            "file_type": kind.ext,
            "bytes": bytes.len(),
        }),
        // The source URL is named here, not just in `data.url`: a turn
        // that downloads two documents gets two `cached_path`s and one
        // sentence to tell them apart by, and a model reading only the
        // message has otherwise no way to know which file is which. (A
        // real transcript shows one concluding, wrongly, that the second
        // download had overwritten the first.)
        Some(&format!(
            "{url} is a {} file, not an HTML page; downloaded to cache. {}{}",
            kind.ext,
            kind.hint,
            doc_open_hint(kind.ext)
        )),
        false,
        None,
    )
}

// ---------------------------------------------------------------------------
// Fallbacks: alternate versions and the archive
// ---------------------------------------------------------------------------

/// Time left for one more fallback fetch, or `None` when too little remains.
fn fallback_timeout(deadline: tokio::time::Instant) -> Option<Duration> {
    let left = deadline.saturating_duration_since(tokio::time::Instant::now());
    (left >= FALLBACK_MIN).then(|| left.min(FALLBACK_TIMEOUT))
}

/// The `charset` a response's `Content-Type` header declares.
fn charset_of(response: &reqwest::Response) -> Option<String> {
    response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(crate::decode::header_charset)
}

/// Fetch a fallback URL (SSRF-checked like any other) and return its body as
/// text, if it answered 2xx within the budget.
async fn fetch_text(
    client: &reqwest::Client,
    url: &str,
    deadline: tokio::time::Instant,
) -> Option<String> {
    let timeout = fallback_timeout(deadline)?;
    check_target(url).await.ok()?;
    let response = send(client, url, Some(timeout)).await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    let charset = charset_of(&response);
    let body = read_body_capped(response, SCRAPE_MAX_BODY_BYTES)
        .await
        .ok()?;
    Some(crate::decode::decode_text(&body, charset.as_deref()))
}

/// The page's content from a script-free version of it — its WordPress REST
/// record, its AMP page, or its entry in the site's feed — when one renders
/// to clearly more than the page itself gave (`have` plain-text chars).
async fn from_alternates(
    client: &reqwest::Client,
    url: &str,
    links: &crate::discover::PageLinks,
    opts: &ScrapeOpts,
    deadline: tokio::time::Instant,
    have: usize,
) -> Option<String> {
    let good_enough = |envelope: &str| {
        let n = success_len(envelope);
        n >= 300 && n * 2 > have * 3
    };

    if let Some(api) = &links.wp_json {
        if let Some(body) = fetch_text(client, api, deadline).await {
            if let Some(html) = crate::alternates::wordpress_html(&body) {
                let out = render_alternate(&html, url, api, opts).await;
                if good_enough(&out) {
                    return Some(mark_source(out, "wordpress_api", api, None));
                }
            }
        }
    }
    if let Some(amp) = &links.amp {
        if let Some(html) = fetch_text(client, amp, deadline).await {
            let out = render_alternate(&html, url, amp, opts).await;
            if good_enough(&out) {
                return Some(mark_source(out, "amp", amp, None));
            }
        }
    }
    for feed in &links.feeds {
        if let Some(xml) = fetch_text(client, feed, deadline).await {
            if let Some(html) = crate::alternates::feed_entry_html(&xml, url) {
                let out = render_alternate(&html, url, feed, opts).await;
                if good_enough(&out) {
                    return Some(mark_source(out, "feed", feed, None));
                }
            }
        }
    }
    None
}

async fn render_alternate(html: &str, url: &str, source_url: &str, opts: &ScrapeOpts) -> String {
    let (html, url, source_url, opts) = (
        html.to_string(),
        url.to_string(),
        source_url.to_string(),
        opts.clone(),
    );
    crate::config::spawn_blocking(move || {
        render_scrape_result(
            &html,
            &url,
            &source_url,
            "text/html",
            opts.query.as_deref(),
            &opts.output_format,
            opts.offset,
            opts.max_chars,
            opts.include_links,
            opts.favor_precision,
        )
    })
    .await
    .unwrap_or_default()
}

/// The Wayback Machine's closest snapshot of `url`, read like the page
/// itself (a document snapshot is downloaded). `why` says what was wrong
/// with the live page; the result's message names the snapshot's date, so
/// the model knows it is reading an archived and possibly stale copy.
async fn from_archive(
    client: &reqwest::Client,
    url: &str,
    opts: &ScrapeOpts,
    deadline: tokio::time::Instant,
    why: &str,
) -> Option<String> {
    let api = url::Url::parse_with_params("https://archive.org/wayback/available", &[("url", url)])
        .ok()?;
    let listed = match fetch_text(client, api.as_str(), deadline).await {
        Some(body) => crate::alternates::wayback_snapshot(&body, url),
        None => None,
    };
    let snapshot = match &listed {
        Some((snapshot, _)) => snapshot.clone(),
        None => crate::alternates::wayback_latest(url),
    };

    let timeout = fallback_timeout(deadline)?;
    check_target(&snapshot).await.ok()?;
    let response = send(client, &snapshot, Some(timeout)).await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    // Asked for the latest capture, the archive redirects to one with a date.
    let (snapshot, timestamp) = match listed {
        Some(found) => found,
        None => {
            let landed = response.url().to_string();
            let ts = crate::alternates::wayback_timestamp(&landed)?;
            (landed, ts)
        }
    };
    let (out, page) = read_response(response, url, opts, Some(url)).await;
    if error_code(&out).is_some() {
        return None;
    }
    let date = crate::alternates::wayback_date(&timestamp);
    let note =
        format!("Archived copy from {date} (Wayback Machine): {why}. It may be out of date.");
    let out = mark_source(out, "wayback", &snapshot, Some((&note, &date)));
    Some(match page {
        Some(page) if opts.offset == 0 => attach_documents(out, &page.links.documents),
        _ => out,
    })
}

// ---------------------------------------------------------------------------
// Envelope helpers
// ---------------------------------------------------------------------------

/// An envelope's `error_code`, or `None` for a success.
fn error_code(envelope: &str) -> Option<String> {
    let v: Value = serde_json::from_str(envelope).ok()?;
    (v.get("status").and_then(Value::as_str) == Some("error"))
        .then(|| {
            v.get("error_code")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .flatten()
}

/// Plain-text chars a success carries in all (`char_count_total`, else what
/// it returned); 0 for an error.
fn success_len(envelope: &str) -> usize {
    let Ok(v) = serde_json::from_str::<Value>(envelope) else {
        return 0;
    };
    if v.get("status").and_then(Value::as_str) != Some("success") {
        return 0;
    }
    v.pointer("/metadata/char_count_total")
        .or_else(|| v.pointer("/metadata/char_count_returned"))
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize
}

/// A success whose whole page held almost nothing (an HTML shell with a
/// title and a cookie notice).
fn thin_success(envelope: &str) -> bool {
    let Ok(v) = serde_json::from_str::<Value>(envelope) else {
        return false;
    };
    v.get("status").and_then(Value::as_str) == Some("success")
        && v.pointer("/metadata/cached_path").is_none()
        && v.pointer("/metadata/char_count_total")
            .and_then(Value::as_u64)
            .is_some_and(|n| (n as usize) < crate::embedded::THIN_TEXT_CHARS)
}

/// Record where a fallback's content came from: `metadata.source` and
/// `metadata.source_url`, plus (for an archived copy) a message and the
/// snapshot date. A download envelope has no metadata; one is added.
fn mark_source(
    envelope: String,
    source: &str,
    source_url: &str,
    note: Option<(&str, &str)>,
) -> String {
    let Ok(mut v) = serde_json::from_str::<Value>(&envelope) else {
        return envelope;
    };
    let Some(obj) = v.as_object_mut() else {
        return envelope;
    };
    let meta = obj
        .entry("metadata")
        .or_insert_with(|| Value::Object(Map::new()));
    if let Some(meta) = meta.as_object_mut() {
        meta.insert("source".into(), json!(source));
        meta.insert("source_url".into(), json!(source_url));
        if let Some((_, date)) = note {
            meta.insert("snapshot_date".into(), json!(date));
        }
    }
    if let Some((message, _)) = note {
        let combined = match obj.get("message").and_then(Value::as_str) {
            Some(existing) if !existing.is_empty() => format!("{message} {existing}"),
            _ => message.to_string(),
        };
        obj.insert("message".into(), json!(combined));
    }
    serde_json::to_string(&v).unwrap_or(envelope)
}

/// Put the page's document candidates on its envelope: under `metadata` on
/// a success, at the top level on an error (an email-gated report page that
/// the page check called a paywall still names its PDF), with a line telling
/// the model what to do with them.
fn attach_documents(envelope: String, documents: &[crate::discover::DocCandidate]) -> String {
    if documents.is_empty() {
        return envelope;
    }
    let Ok(mut v) = serde_json::from_str::<Value>(&envelope) else {
        return envelope;
    };
    let list: Vec<Value> = documents
        .iter()
        .map(|d| {
            json!({
                "url": d.url,
                "label": d.label,
                "file_type": d.file_type,
                "found_in": d.source,
            })
        })
        .collect();
    let direct = documents.iter().filter(|d| d.file_type.is_some()).count();
    let line = if direct > 0 {
        format!(
            "The page links {direct} document file(s) (document_candidates); pass one's url to \
             lean_web_scrape to download it."
        )
    } else {
        "The page names where its form leads (document_candidates); that page may hold the \
         download link."
            .to_string()
    };
    let Some(obj) = v.as_object_mut() else {
        return envelope;
    };
    let is_error = obj.get("status").and_then(Value::as_str) == Some("error");
    if is_error {
        obj.insert("document_candidates".into(), Value::Array(list));
        let hint = match obj.get("hint").and_then(Value::as_str) {
            Some(h) if !h.is_empty() => format!("{line} {h}"),
            _ => line,
        };
        obj.insert("hint".into(), json!(hint));
    } else {
        let meta = obj
            .entry("metadata")
            .or_insert_with(|| Value::Object(Map::new()));
        if let Some(meta) = meta.as_object_mut() {
            meta.insert("document_candidates".into(), Value::Array(list));
        }
        let message = match obj.get("message").and_then(Value::as_str) {
            Some(m) if !m.is_empty() => format!("{m} {line}"),
            _ => line,
        };
        obj.insert("message".into(), json!(message));
    }
    serde_json::to_string(&v).unwrap_or(envelope)
}

/// How much raw HTML the page check keeps for a page that extracted to
/// nothing (its visible text is all there is to judge).
const PAGE_HEAD_CHARS: usize = 64 * 1024;

/// Visible text from raw HTML, roughly: scripts, styles and tags dropped,
/// whitespace collapsed. Only for the page check, which needs a gist.
fn rough_text(html: &str) -> String {
    use std::sync::OnceLock;
    static NOISE: OnceLock<regex::Regex> = OnceLock::new();
    static TAG: OnceLock<regex::Regex> = OnceLock::new();
    let noise = NOISE.get_or_init(|| {
        regex::Regex::new(r"(?is)<(script|style|noscript)[^>]*>.*?</(script|style|noscript)>")
            .expect("static regex")
    });
    let tag = TAG.get_or_init(|| regex::Regex::new(r"(?s)<[^>]*>").expect("static regex"));
    let quiet = noise.replace_all(html, " ");
    let text = tag.replace_all(&quiet, " ");
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn title_of(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let Some(start) = lower.find("<title") else {
        return String::new();
    };
    let Some(open_end) = lower[start..].find('>').map(|i| start + i + 1) else {
        return String::new();
    };
    let end = lower[open_end..]
        .find("</title")
        .map_or(open_end, |i| open_end + i);
    html.get(open_end..end).unwrap_or("").trim().to_string()
}

/// The error a page-check label turns into, or `None` to keep the result.
fn relabel(kind: crate::decider::PageKind, url: &str) -> Option<String> {
    use crate::decider::PageKind;
    match kind {
        PageKind::Content => None,
        PageKind::Challenge => Some(error_response(
            "SCRAPE_CHALLENGE",
            "The site answered with a bot check instead of the page.",
            Some(url),
            Some(
                "This site blocks automated reading. Use lean_web_search to find another source \
                 for the same information.",
            ),
        )),
        PageKind::PaywallOrLogin => Some(error_response(
            "SCRAPE_PAYWALL",
            "The page is behind a paywall or login.",
            Some(url),
            Some("Only a teaser is public. Look for another source with lean_web_search."),
        )),
        PageKind::ErrorPage => Some(error_response(
            "SCRAPE_ERROR_PAGE",
            "The site returned an error page rather than the content.",
            Some(url),
            Some("The page may have moved or been removed. Try lean_web_search."),
        )),
        PageKind::EmptyShell => Some(error_response(
            "SCRAPE_EMPTY",
            "The page needs JavaScript to show its content.",
            Some(url),
            Some("Try a different URL for the same content, or use lean_web_search."),
        )),
    }
}

/// Run the page check over a rendered scrape result: a success that is
/// really a challenge, paywall or error page becomes the matching error; an
/// empty extraction gets a more precise reason. Any other case — or no
/// decision model, the check off, no confident answer — returns `rendered`
/// unchanged.
async fn check_rendered_page(rendered: String, url: &str, html_head: &str) -> String {
    let Some(decider) = crate::decider::Decider::current("page_classify") else {
        return rendered;
    };
    let Ok(v) = serde_json::from_str::<Value>(&rendered) else {
        return rendered;
    };
    let (title, text) = match v.get("status").and_then(Value::as_str) {
        Some("success") => (
            v.pointer("/metadata/title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            v.get("data")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        ),
        Some("error") if v.get("error_code").and_then(Value::as_str) == Some("SCRAPE_EMPTY") => {
            (title_of(html_head), rough_text(html_head))
        }
        _ => return rendered,
    };
    match decider.classify_page(&title, &text).await {
        Some((kind, _)) => relabel(kind, url).unwrap_or(rendered),
        None => rendered,
    }
}

/// The page check for a non-2xx response: read a little of the body and ask.
/// `None` keeps the plain HTTP error.
async fn check_failed_page(response: reqwest::Response, url: &str) -> Option<String> {
    let decider = crate::decider::Decider::current("page_classify")?;
    let charset = charset_of(&response);
    let body = read_body_capped(response, PAGE_HEAD_CHARS).await.ok()?;
    let html = crate::decode::decode_text(&body, charset.as_deref());
    let (kind, _) = decider
        .classify_page(&title_of(&html), &rough_text(&html))
        .await?;
    relabel(kind, url)
}

/// The pure half of `web_scrape`: everything after the HTTP response body is
/// in hand. Split out so the whole capping/filtering/metadata contract is
/// testable without a network round trip.
#[allow(clippy::too_many_arguments)]
pub fn render_scrape_result(
    html: &str,
    url: &str,
    final_url: &str,
    content_type: &str,
    query: Option<&str>,
    output_format: &str,
    offset: usize,
    max_chars: Option<usize>,
    include_links: bool,
    favor_precision: bool,
) -> String {
    let text_mode = output_format.eq_ignore_ascii_case("text");

    let Some((body_md, page_meta, extracted_from)) =
        extract_page(html, favor_precision, include_links)
    else {
        return error_response(
            "SCRAPE_EMPTY",
            "No extractable body content found.",
            Some(url),
            Some(
                "The page may be a JavaScript SPA or behind a paywall. Try a different URL \
                 or use lean_web_search.",
            ),
        );
    };

    if body_md.trim().is_empty() {
        return error_response(
            "SCRAPE_EMPTY",
            "No extractable body content found.",
            Some(url),
            Some(
                "The page may be a JavaScript SPA or behind a paywall. Try a different URL \
                 or use lean_web_search.",
            ),
        );
    }

    let blocks = split_markdown_blocks(&body_md);
    // Only fields that say something: no `final_url` equal to `url`, no
    // empty title, site name or date. Every page read carried them.
    let mut base_meta = Map::new();
    base_meta.insert("url".into(), json!(url));
    if final_url != url {
        base_meta.insert("final_url".into(), json!(final_url));
    }
    for (key, value) in [
        ("title", &page_meta.title),
        ("sitename", &page_meta.sitename),
        ("date", &page_meta.date),
    ] {
        if let Some(v) = value.as_deref().filter(|v| !v.trim().is_empty()) {
            base_meta.insert(key.into(), json!(v));
        }
    }
    base_meta.insert("content_type".into(), json!(content_type));
    if extracted_from != "html" {
        base_meta.insert("extracted_from".into(), json!(extracted_from));
    }

    if let Some(q) = query.filter(|q| !q.trim().is_empty()) {
        let pieces = passages(&blocks);
        let texts: Vec<&str> = pieces.iter().map(|p| p.text.as_str()).collect();
        let ranked = rank(&texts, q);
        let total = ranked.len();
        let found: Vec<String> = ranked
            .into_iter()
            .skip(offset)
            .take(QUERY_MAX_PASSAGES)
            .map(|i| texts[i].to_string())
            .collect();
        let (mut capped_text, n_used) =
            cap_blocks_by_chars(&found, max_chars.unwrap_or(QUERY_MAX_CHARS_DEFAULT));
        if text_mode {
            capped_text = markdown_to_text(&capped_text);
        }
        let next = offset + n_used;
        let has_more = next < total;
        let message = if total == 0 {
            // What the page does cover, so the next call is not a guess.
            let headings: Vec<String> = blocks
                .iter()
                .filter(|b| b.starts_with('#'))
                .take(12)
                .map(|b| b.trim_start_matches('#').trim().chars().take(80).collect())
                .collect();
            let covers = match headings.is_empty() {
                true => String::new(),
                false => format!(" Its headings: {}.", headings.join("; ")),
            };
            format!(
                "Nothing on this page matches '{q}'.{covers} Try other words, or leave out \
                 `query` to read the page."
            )
        } else {
            format!(
                "The best of {total} matching passages. Leave out `query` to read the whole page."
            )
        };

        let mut meta = base_meta;
        meta.insert("total_matches".into(), json!(total));
        if has_more {
            meta.insert("next_offset".into(), json!(next));
        }

        return success_response(
            json!(capped_text),
            Some(&message),
            has_more,
            Some(Value::Object(meta)),
        );
    }

    let cap = max_chars.unwrap_or(SCRAPE_MAX_CHARS_DEFAULT);
    let remaining: Vec<String> = blocks.iter().skip(offset).cloned().collect();
    let (mut returned_text, n_used) = cap_blocks_by_chars(&remaining, cap);
    if text_mode {
        returned_text = markdown_to_text(&returned_text);
    }
    let end_idx = offset + n_used;
    let has_more = end_idx < blocks.len();
    let full_len: usize = blocks.join("\n\n").chars().count();

    let mut meta = base_meta;
    // What was returned equals the total unless the page continues.
    if has_more || offset > 0 {
        meta.insert(
            "char_count_returned".into(),
            json!(returned_text.chars().count()),
        );
    }
    meta.insert("char_count_total".into(), json!(full_len));
    if offset > 0 {
        meta.insert("offset".into(), json!(offset));
    }
    if has_more {
        meta.insert("next_offset".into(), json!(end_idx));
        if offset == 0 && crate::config::current().docs {
            meta.insert(WHOLE_PAGE.into(), json!(body_md));
        }
    }

    success_response(
        json!(returned_text),
        None,
        has_more,
        Some(Value::Object(meta)),
    )
}

/// Lines of a saved page its result shows.
const SAVED_PREVIEW_LINES: usize = 15;
const SAVED_PREVIEW_CHARS: usize = 1500;

/// `lean_web_scrape` with `path`: the whole page, or the document a link
/// leads to, saved to `path` by this process rather than returned for the
/// model to copy into a file. Retyping a scraped page through
/// `lean_file_write` was what 17 of 43 long writes in Kitty's chats did:
/// minutes of generation each, and an inexact copy. The result is short: the
/// file, its size and its opening lines.
///
/// `path` is absolute by the time it arrives: the engine makes a relative
/// one absolute against the chat's folder, and checks it like any other path
/// argument (a save outside the chat's folders asks first).
pub async fn web_scrape_to_file(
    url: &str,
    path: &str,
    output_format: &str,
    include_links: bool,
    favor_precision: bool,
) -> String {
    let target = std::path::PathBuf::from(path.trim());
    if !target.is_absolute() {
        return error_response(
            "INVALID_ARGUMENT",
            "path must be a full path to save the page to.",
            Some(path),
            Some("Give the file's full path, inside the chat's folder."),
        );
    }
    if let Err(why) = crate::paths::validate_save_target(&target) {
        return error_response(
            "PATH_OUTSIDE_ALLOWED",
            &why,
            Some(path),
            Some("Give a valid file path inside the chat's folder."),
        );
    }
    let out = web_scrape(
        url,
        None,
        output_format,
        0,
        Some(usize::MAX),
        include_links,
        favor_precision,
    )
    .await;
    crate::config::spawn_blocking(move || save_scrape_result(&out, &target))
        .await
        .unwrap_or_else(|e| {
            error_response(
                "SAVE_FAILED",
                "Could not save the scraped file.",
                Some(&e.to_string()),
                None,
            )
        })
}

/// Write `bytes` atomically via a sibling temp file + rename (cleaning up on error).
fn write_bytes_atomic(target: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let parent = target.parent().unwrap_or_else(|| std::path::Path::new("."));
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = parent.join(format!(".kitty-scrape-{}-{seq}.tmp", std::process::id()));
    let res = (|| {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.flush()?;
        drop(f);
        std::fs::rename(&tmp, target)
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// Save what a scrape returned to `target`: a page's text with a `Source:`
/// line, or a downloaded document's own bytes. A failed scrape is returned as
/// it was.
/// A note when a page or document is saved inside an `outputs/` folder,
/// which Kitty shows the user as the chat's deliverables. A delegate saved
/// ten raw search-API results there in one research turn: a source belongs
/// in work/ unless the user asked for the file itself.
pub(crate) fn saved_in_outputs_note(target: &std::path::Path) -> Option<&'static str> {
    let in_outputs = target.components().any(|c| {
        c.as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case("outputs")
    });
    in_outputs.then_some(
        "This is in outputs/, which the user sees as the finished deliverables. Unless the user \
         asked for this file, save sources and data like it under work/ (e.g. work/sources/) \
         instead, and remove this copy.",
    )
}

/// `message` with the outputs/ note added when `target` is in outputs/.
fn with_outputs_note(message: String, target: &std::path::Path) -> String {
    match saved_in_outputs_note(target) {
        Some(note) => format!("{message} {note}"),
        None => message,
    }
}

fn save_scrape_result(out: &str, target: &std::path::Path) -> String {
    let Ok(v) = serde_json::from_str::<Value>(out) else {
        return out.to_string();
    };
    if v["status"] != "success" {
        return out.to_string();
    }
    let shown = target.to_string_lossy().into_owned();
    if let Some(parent) = target.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            return error_response(
                "SAVE_FAILED",
                "Could not create the folder to save into.",
                Some(&e.to_string()),
                None,
            );
        }
    }
    let url = v["metadata"]["final_url"]
        .as_str()
        .or_else(|| v["metadata"]["url"].as_str())
        .or_else(|| v["data"]["url"].as_str())
        .unwrap_or("")
        .to_string();
    // A document: its file, as downloaded.
    if let Some(cached) = v["data"]["cached_path"].as_str() {
        let cached_path = std::path::Path::new(cached);
        let same_file = match (
            std::fs::canonicalize(cached_path),
            std::fs::canonicalize(target),
        ) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        };
        let copy_res = if same_file {
            std::fs::metadata(cached_path).map(|m| m.len())
        } else {
            // Stream-copy via a sibling temp file + rename so partial writes
            // never corrupt target and large PDFs aren't buffered in RAM.
            static COPY_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let parent = target.parent().unwrap_or_else(|| std::path::Path::new("."));
            let seq = COPY_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let tmp = parent.join(format!(".kitty-copy-{}-{seq}.tmp", std::process::id()));
            let res = std::fs::copy(cached_path, &tmp).and_then(|n| {
                std::fs::rename(&tmp, target)?;
                Ok(n)
            });
            if res.is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
            res
        };
        return match copy_res {
            Ok(bytes) => success_response(
                json!({
                    "path": shown,
                    "url": url,
                    "file_type": v["data"]["file_type"],
                    "bytes": bytes,
                    "cached_path": cached,
                }),
                Some(&with_outputs_note(
                    format!(
                        "Downloaded {url} and saved it to {shown}. Open it with the reader for its type.{}",
                        doc_open_hint(v["data"]["file_type"].as_str().unwrap_or(""))
                    ),
                    target,
                )),
                false,
                None,
            ),
            Err(e) => error_response(
                "SAVE_FAILED",
                "Could not save the downloaded file.",
                Some(&e.to_string()),
                Some(&format!("It is still in the download cache at {cached}.")),
            ),
        };
    }
    let Some(text) = v["data"].as_str() else {
        return out.to_string();
    };
    let body = format!("Source: {url}\n\n{text}\n");
    if let Err(e) = write_bytes_atomic(target, body.as_bytes()) {
        return error_response(
            "SAVE_FAILED",
            "Could not write the page to the file.",
            Some(&e.to_string()),
            None,
        );
    }
    let mut preview: String = text
        .lines()
        .take(SAVED_PREVIEW_LINES)
        .collect::<Vec<_>>()
        .join("\n");
    if preview.chars().count() > SAVED_PREVIEW_CHARS {
        preview = preview
            .chars()
            .take(SAVED_PREVIEW_CHARS)
            .collect::<String>()
            + "…";
    }
    let body_chars = body.chars().count();
    let mut data = json!({
        "path": shown,
        "url": url,
        "chars": body_chars,
        "lines": body.lines().count(),
        "beginning": preview,
    });
    if let Some(title) = v["metadata"]["title"].as_str().filter(|t| !t.is_empty()) {
        data["title"] = json!(title);
    }
    // `doc_open` goes by the extension, and a model may save a page as .html.
    let opens = target
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| matches!(e, "md" | "markdown" | "txt" | "text"));
    let reader = if crate::config::current().docs && opens && body_chars > SCRAPE_MAX_CHARS_DEFAULT
    {
        "doc_open there maps its sections, then doc_find finds something in it and doc_read reads a part."
    } else {
        "Read it with lean_file_read."
    };
    let mut message =
        format!("Saved the page's text to {shown} ({body_chars} characters). {reader}");
    // Say so when the text came from an archived copy, or another stand-in.
    if let Some(m) = v["message"].as_str().filter(|m| !m.is_empty()) {
        message = format!("{m} {message}");
    }
    let message = with_outputs_note(message, target);
    success_response(data, Some(&message), false, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_source_saved_in_outputs_gets_a_note_and_one_in_work_does_not() {
        use std::path::Path;
        for p in [
            "C:/chat/outputs/cr_wiley.json",
            "outputs/sources/page-1.md",
            "C:/chat/Outputs/paper.pdf",
            // A backslash separates folders only on Windows.
            #[cfg(windows)]
            "C:\\chat\\Outputs\\paper.pdf",
        ] {
            let note = saved_in_outputs_note(Path::new(p)).unwrap();
            assert!(note.contains("work/"), "{p}");
        }
        for p in [
            "C:/chat/work/sources/cr.json",
            "work/page.md",
            "C:/chat/outputs_old/a.md",
        ] {
            assert!(saved_in_outputs_note(Path::new(p)).is_none(), "{p}");
        }
    }

    #[tokio::test]
    async fn a_long_page_saved_to_a_path_names_the_document_tools_when_offered() {
        let dir = std::env::temp_dir().join(format!("kw-save-docs-{}", std::process::id()));
        let saved = |docs: bool, page: String| {
            let (cfg, target) = (chat_config(&dir, docs), dir.join("page.md"));
            crate::config::scope(cfg, async move { save_scrape_result(&page, &target) })
        };
        let page =
            |chars: usize| success_response(json!("word ".repeat(chars / 5)), None, false, None);
        let (short, long) = (page(2_000), page(SCRAPE_MAX_CHARS_DEFAULT * 2));
        assert!(saved(true, long.clone()).await.contains("doc_open"));
        // A page one reply would have held needs no map.
        assert!(!saved(true, short).await.contains("doc_open"));
        assert!(!saved(false, long).await.contains("doc_open"));

        let pdf = dir.join("in.pdf");
        std::fs::write(&pdf, b"%PDF-1.7 x").unwrap();
        let doc = success_response(
            json!({"cached_path": pdf.to_string_lossy(), "url": "https://x.test/r.pdf", "file_type": "pdf"}),
            None,
            false,
            None,
        );
        assert!(saved(true, doc.clone()).await.contains("doc_open"));
        assert!(!saved(false, doc).await.contains("doc_open"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_saved_page_is_written_with_its_source_and_previewed() {
        let dir = std::env::temp_dir().join(format!("kw-save-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let target = dir.join("pages").join("article.md");
        let page = success_response(
            json!("# Heading\n\nThe body text."),
            None,
            false,
            Some(
                json!({"url": "https://x.test/a", "final_url": "https://x.test/a/", "title": "Heading"}),
            ),
        );
        let out: Value = serde_json::from_str(&save_scrape_result(&page, &target)).unwrap();
        assert_eq!(out["status"], "success", "{out}");
        assert_eq!(out["data"]["title"], "Heading");
        assert!(out["data"]["beginning"]
            .as_str()
            .unwrap()
            .starts_with("# Heading"));
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "Source: https://x.test/a/\n\n# Heading\n\nThe body text.\n"
        );

        // A document: its bytes, copied from the download cache.
        let cached = dir.join("cached.pdf");
        std::fs::write(&cached, b"%PDF-1.7 x").unwrap();
        let doc = success_response(
            json!({"cached_path": cached.to_string_lossy(), "url": "https://x.test/r.pdf", "file_type": "pdf"}),
            None,
            false,
            None,
        );
        let target = dir.join("report.pdf");
        let out: Value = serde_json::from_str(&save_scrape_result(&doc, &target)).unwrap();
        assert_eq!(out["data"]["bytes"], 10);
        assert_eq!(std::fs::read(&target).unwrap(), b"%PDF-1.7 x");

        // A failed scrape is passed back untouched, and nothing is written.
        let failed = error_response("SCRAPE_EMPTY", "nothing", None, None);
        assert_eq!(save_scrape_result(&failed, &dir.join("x.md")), failed);
        assert!(!dir.join("x.md").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_relative_save_path_is_refused() {
        let out =
            web_scrape_to_file("https://x.test", "notes/a.md", "markdown", false, false).await;
        assert!(out.contains("INVALID_ARGUMENT"), "{out}");
    }

    /// A chat's configuration in a temporary home, with or without the tools
    /// that open a saved page.
    fn chat_config(
        home: &std::path::Path,
        docs: bool,
    ) -> std::sync::Arc<crate::config::InProcessConfig> {
        std::sync::Arc::new(crate::config::InProcessConfig {
            chat: Some("c1".into()),
            plugin_home: Some(home.to_path_buf()),
            docs,
            ..Default::default()
        })
    }

    async fn rendered(url: &str, html: &str, query: Option<&str>, offset: usize) -> String {
        let out = render_scrape_result(
            html,
            url,
            url,
            "text/html",
            query,
            "markdown",
            offset,
            Some(1500),
            false,
            false,
        );
        keep_whole_page(out, url, false, false).await
    }

    fn long_html(title: &str, sections: usize) -> String {
        let body: String = (0..sections)
            .map(|i| {
                format!(
                    "<h2>Part {i}</h2><p>{}</p>",
                    format!("Sentence {i} of the {title} page says something real. ").repeat(12)
                )
            })
            .collect();
        format!("<html><head><title>{title}</title></head><body><article>{body}</article></body></html>")
    }

    #[tokio::test]
    async fn a_page_cut_short_is_saved_whole_only_for_a_session_that_can_open_it() {
        use crate::config::scope;
        let home = std::env::temp_dir().join(format!("kw-whole-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let (on, off) = (chat_config(&home, true), chat_config(&home, false));
        let (long, short) = (long_html("Tides", 9), long_html("Tides", 1));
        let url = "https://a.org/docs/index.html?v=2#top";

        let plain = scope(off.clone(), rendered(url, &long, None, 0)).await;
        assert!(
            !plain.contains("saved_path") && !plain.contains(WHOLE_PAGE),
            "{plain}"
        );
        assert!(
            !home.exists(),
            "nothing is written for a session without the tools"
        );

        let kept = scope(on.clone(), rendered(url, &long, None, 0)).await;
        let (p, k): (Value, Value) = (
            serde_json::from_str(&plain).unwrap(),
            serde_json::from_str(&kept).unwrap(),
        );
        assert_eq!(p["data"], k["data"], "the text itself is the same");
        assert_eq!(p["metadata"]["next_offset"], k["metadata"]["next_offset"]);
        assert!(k["message"].as_str().unwrap().contains("doc_open"));
        let file = std::path::PathBuf::from(k["metadata"]["saved_path"].as_str().unwrap());
        let whole = std::fs::read_to_string(&file).unwrap();
        assert!(
            whole.contains("## Part 0") && whole.contains("Sentence 8"),
            "{whole}"
        );
        let log =
            std::fs::read_to_string(home.join(".cache/kitty-chats/c1/download-sources.jsonl"))
                .unwrap();
        let line: Value = serde_json::from_str(log.trim()).unwrap();
        assert_eq!(line["title"], "Tides");
        assert_eq!(line["file"], file.file_name().unwrap().to_str().unwrap());

        // The same page again leaves the file alone, so its id still holds.
        let before = std::fs::metadata(&file).unwrap().modified().unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        let again = scope(on.clone(), rendered(url, &long, None, 0)).await;
        assert_eq!(again, kept);
        assert_eq!(
            std::fs::metadata(&file).unwrap().modified().unwrap(),
            before
        );

        // Another site's page of the same name has a file of its own.
        let other = scope(
            on.clone(),
            rendered("https://b.org/index.html", &long, None, 0),
        )
        .await;
        let other: Value = serde_json::from_str(&other).unwrap();
        assert_ne!(other["metadata"]["saved_path"], k["metadata"]["saved_path"]);

        // A page that fits, a search in the page and a later part: as before.
        for (html, q, offset) in [
            (&short, None, 0),
            (&long, Some("Sentence 3"), 0),
            (&long, None, 4),
        ] {
            let with = scope(on.clone(), rendered(url, html, q, offset)).await;
            let without = scope(off.clone(), rendered(url, html, q, offset)).await;
            assert_eq!(with, without);
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    #[tokio::test]
    async fn a_page_that_cannot_be_saved_is_answered_as_always() {
        use crate::config::scope;
        let home = std::env::temp_dir().join(format!("kw-blocked-{}", std::process::id()));
        std::fs::write(&home, "a file where the folder should be").unwrap();
        let html = long_html("Tides", 9);
        let kept = scope(
            chat_config(&home, true),
            rendered("https://a.org/x", &html, None, 0),
        )
        .await;
        let plain = scope(
            chat_config(&home, false),
            rendered("https://a.org/x", &html, None, 0),
        )
        .await;
        let _ = std::fs::remove_file(&home);
        assert_eq!(kept, plain);
    }

    #[test]
    fn the_page_check_sees_title_and_visible_text_only() {
        let html = "<html><head><title> Just a moment... </title><style>p{}</style><script>var x = 1;</script></head><body><p>Checking your  browser</p></body></html>";
        assert_eq!(title_of(html), "Just a moment...");
        assert_eq!(rough_text(html), "Just a moment... Checking your browser");
    }

    #[test]
    fn page_labels_map_to_error_codes_and_content_keeps_the_result() {
        use crate::decider::PageKind;
        assert!(relabel(PageKind::Content, "u").is_none());
        assert!(relabel(PageKind::Challenge, "u")
            .unwrap()
            .contains("SCRAPE_CHALLENGE"));
        assert!(relabel(PageKind::PaywallOrLogin, "u")
            .unwrap()
            .contains("SCRAPE_PAYWALL"));
    }

    #[tokio::test]
    async fn without_a_decision_model_the_rendered_page_is_untouched() {
        let rendered = success_response(json!("body"), None, false, None);
        let cfg = std::sync::Arc::new(crate::config::InProcessConfig::default());
        let out = crate::config::scope(cfg, check_rendered_page(rendered.clone(), "u", "")).await;
        assert_eq!(out, rendered);
    }

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn split_blocks_keeps_fenced_code_with_blank_lines_intact() {
        let md = "Intro paragraph.\n\n```rust\nfn a() {}\n\nfn b() {}\n```\n\nOutro.";
        let blocks = split_markdown_blocks(md);
        assert_eq!(blocks.len(), 3, "got {blocks:#?}");
        assert!(blocks[1].starts_with("```rust"));
        assert!(blocks[1].ends_with("```"));
        assert!(blocks[1].contains("fn a()") && blocks[1].contains("fn b()"));
    }

    #[test]
    fn split_blocks_collapses_runs_of_blank_lines() {
        assert_eq!(split_markdown_blocks("a\n\n\n\n\nb"), s(&["a", "b"]));
    }

    #[test]
    fn split_blocks_on_empty_input_is_empty() {
        assert!(split_markdown_blocks("").is_empty());
        assert!(split_markdown_blocks("   \n\n  ").is_empty());
    }

    #[test]
    fn strip_links_rewrites_prose_but_not_code_fences() {
        let md = "See [the docs](https://example.com/docs).\n\n```\ncurl [x](https://y.z)\n```\n\nAnd [more](http://m.n).";
        let out = strip_markdown_links(md);
        assert!(out.contains("See the docs."));
        assert!(out.contains("And more."));
        // The URL inside the fence must survive untouched.
        assert!(out.contains("curl [x](https://y.z)"), "got {out}");
    }

    #[test]
    fn cap_blocks_never_cuts_mid_block() {
        let blocks = s(&["aaaa", "bbbb", "cccc"]);
        let (text, n) = cap_blocks_by_chars(&blocks, 10);
        // "aaaa" + "\n\n" + "bbbb" = 10 chars exactly; a third would exceed.
        assert_eq!(n, 2);
        assert_eq!(text, "aaaa\n\nbbbb");
    }

    #[test]
    fn cap_blocks_truncates_a_single_oversized_block_rather_than_returning_nothing() {
        let blocks = s(&["x".repeat(100).as_str()]);
        let (text, n) = cap_blocks_by_chars(&blocks, 10);
        assert_eq!(n, 1);
        assert_eq!(text.chars().count(), 10);
    }

    #[test]
    fn cap_blocks_on_empty_input() {
        let (text, n) = cap_blocks_by_chars(&[], 100);
        assert!(text.is_empty());
        assert_eq!(n, 0);
    }

    const PAGE: &str = r#"
    <html>
      <head>
        <title>Fallback Title</title>
        <meta property="og:title" content="Real Title">
        <meta property="og:site_name" content="Example Site">
        <meta property="article:published_time" content="2025-03-04">
      </head>
      <body>
        <nav><a href="/somewhere">Navigation link</a></nav>
        <script>var tracking = "SHOULD_NOT_APPEAR";</script>
        <article>
          <h1>Main Heading</h1>
          <p>First paragraph with <a href="https://example.com">a link</a>.</p>
          <p>Second paragraph.</p>
        </article>
        <footer>Footer boilerplate</footer>
      </body>
    </html>
    "#;

    #[test]
    fn extract_prefers_article_and_drops_boilerplate() {
        let (md, meta) = extract_markdown(PAGE, false, false).expect("should extract");
        assert!(md.contains("Main Heading"));
        assert!(md.contains("First paragraph"));
        assert!(md.contains("Second paragraph"));
        assert!(
            !md.contains("SHOULD_NOT_APPEAR"),
            "script body leaked: {md}"
        );
        assert!(!md.contains("Navigation link"), "nav leaked: {md}");
        assert!(!md.contains("Footer boilerplate"), "footer leaked: {md}");

        assert_eq!(meta.title.as_deref(), Some("Real Title"));
        assert_eq!(meta.sitename.as_deref(), Some("Example Site"));
        assert_eq!(meta.date.as_deref(), Some("2025-03-04"));
    }

    #[test]
    fn extract_strips_links_by_default_and_keeps_them_when_asked() {
        let (plain, _) = extract_markdown(PAGE, false, false).unwrap();
        assert!(plain.contains("a link"));
        assert!(
            !plain.contains("https://example.com"),
            "link url leaked: {plain}"
        );

        let (linked, _) = extract_markdown(PAGE, false, true).unwrap();
        assert!(
            linked.contains("https://example.com"),
            "link url missing: {linked}"
        );
    }

    #[test]
    fn extract_falls_back_to_title_tag_when_no_og_title() {
        let html = "<html><head><title>Only Title</title></head><body><article><p>Body text here.</p></article></body></html>";
        let (_, meta) = extract_markdown(html, false, false).unwrap();
        assert_eq!(meta.title.as_deref(), Some("Only Title"));
    }

    #[test]
    fn extract_returns_none_for_a_page_with_no_body_content() {
        assert!(extract_markdown(
            "<html><head><title>t</title></head><body></body></html>",
            false,
            false
        )
        .is_none());
        assert!(extract_markdown("", false, false).is_none());
    }

    #[test]
    fn favor_precision_declines_the_body_wide_fallback() {
        // No <article>/<main>/#content — recall mode falls back to <body>,
        // precision mode declines and reports nothing extractable.
        let html = "<html><body><p>Loose prose with no semantic container.</p></body></html>";
        assert!(
            extract_markdown(html, false, false).is_some(),
            "recall mode should extract"
        );
        assert!(
            extract_markdown(html, true, false).is_none(),
            "precision mode should decline"
        );
    }

    #[test]
    fn render_reports_pagination_metadata_and_next_offset() {
        let html = format!(
            "<html><head><title>T</title></head><body><article>{}</article></body></html>",
            (0..20)
                .map(|i| format!("<p>Paragraph number {i} with some filler text.</p>"))
                .collect::<String>()
        );
        let out = render_scrape_result(
            &html,
            "u",
            "fu",
            "text/html",
            None,
            "markdown",
            0,
            Some(120),
            false,
            false,
        );
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["status"], "success");
        assert_eq!(v["truncated"], json!(true));
        let next = v["metadata"]["next_offset"]
            .as_u64()
            .expect("next_offset present");
        assert!(next > 0);
        // The first window: no `offset: 0`.
        assert!(v["metadata"].get("offset").is_none());
        assert_eq!(v["metadata"]["final_url"], json!("fu"));

        // Paging from next_offset returns different content.
        let page2 = render_scrape_result(
            &html,
            "u",
            "fu",
            "text/html",
            None,
            "markdown",
            next as usize,
            Some(120),
            false,
            false,
        );
        let v2: Value = serde_json::from_str(&page2).unwrap();
        assert_ne!(v["data"], v2["data"]);
    }

    #[test]
    fn render_with_a_query_filters_and_reports_match_count() {
        let html = "<html><body><article>\
            <p>Alpha content about zebras.</p>\
            <p>Beta content about aardvarks.</p>\
            <p>Gamma content about zebras again.</p>\
            </article></body></html>";
        let out = render_scrape_result(
            html,
            "u",
            "u",
            "text/html",
            Some("zebras"),
            "markdown",
            0,
            None,
            false,
            false,
        );
        let v: Value = serde_json::from_str(&out).unwrap();
        let data = v["data"].as_str().unwrap();
        assert!(data.contains("zebras"));
        assert!(
            !data.contains("aardvarks"),
            "non-matching block leaked: {data}"
        );
        assert_eq!(v["metadata"]["total_matches"], json!(2));
    }

    #[test]
    fn render_with_a_no_match_query_says_so_without_fabricating_data() {
        let html = "<html><body><article><p>Alpha.</p><p>Beta.</p></article></body></html>";
        let out = render_scrape_result(
            html,
            "u",
            "u",
            "text/html",
            Some("zzzznonexistent"),
            "markdown",
            0,
            None,
            false,
            false,
        );
        let v: Value = serde_json::from_str(&out).unwrap();
        assert!(v["message"]
            .as_str()
            .unwrap()
            .contains("Nothing on this page matches"));
        assert_eq!(v["metadata"]["total_matches"], json!(0));
        // The top of the page is not passed off as an answer.
        assert_eq!(v["data"], json!(""));
    }

    #[test]
    fn render_reports_scrape_empty_for_an_unextractable_page() {
        let out = render_scrape_result(
            "<html><body></body></html>",
            "u",
            "u",
            "text/html",
            None,
            "markdown",
            0,
            None,
            false,
            false,
        );
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["error_code"], "SCRAPE_EMPTY");
        // Must get the scrape-specific hint, not the search one.
        assert!(v["hint"].as_str().unwrap().contains("lean_web_search"));
    }

    #[test]
    fn download_filename_sanitizes_and_forces_extension() {
        assert_eq!(
            download_filename_for("https://e.com/docs/my report.pdf", "pdf"),
            "my_report.pdf"
        );
        assert_eq!(
            download_filename_for("https://e.com/paper", "pdf"),
            "paper.pdf"
        );
        assert_eq!(
            download_filename_for("https://e.com/", "pdf"),
            "downloaded.pdf"
        );
        // Same treatment for every other saveable type, which is the point of
        // generalizing it: an extensionless API path still lands on a name a
        // reader can dispatch on.
        assert_eq!(
            download_filename_for("https://e.com/api/v1/records", "json"),
            "records.json"
        );
        assert_eq!(
            download_filename_for("https://e.com/exports/q3 report.csv", "csv"),
            "q3_report.csv"
        );
        assert_eq!(
            download_filename_for("https://e.com/", "txt"),
            "downloaded.txt"
        );
    }

    /// The classifier is the whole fix: everything non-HTML except PDF used to
    /// be refused outright, with a hint the model could do nothing with.
    #[test]
    fn documents_and_text_types_are_downloaded_not_refused() {
        // Content-type is authoritative when it maps — these URLs have no
        // extension at all, which is the common REST-endpoint shape.
        assert_eq!(
            download_kind("https://e.com/api/records", "application/json")
                .expect("json is saveable")
                .ext,
            "json"
        );
        assert_eq!(
            download_kind("https://e.com/readme", "text/plain")
                .expect("plain text is saveable")
                .ext,
            "txt"
        );
        assert_eq!(
            download_kind(
                "https://e.com/d/1234",
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
            )
            .expect("docx is saveable")
            .ext,
            "docx"
        );
        // …and the extension is the fallback when the server says nothing
        // useful, which is what the old `looks_like_pdf` check did.
        assert_eq!(
            download_kind("https://e.com/report.xlsx", "application/octet-stream")
                .expect("extension fallback")
                .ext,
            "xlsx"
        );
        assert_eq!(
            download_kind("https://e.com/paper.pdf", "")
                .expect("no content-type at all")
                .ext,
            "pdf"
        );
    }

    #[test]
    fn each_saveable_type_names_a_tool_that_can_read_it() {
        // A cached path with no usable next step is no better than the refusal
        // it replaces.
        for (url, ct, want) in [
            ("https://e.com/a.pdf", "", "lean_pdf_read_text"),
            ("https://e.com/a.docx", "", "lean_word_read_text"),
            ("https://e.com/a.xlsx", "", "lean_excel_inspect"),
            ("https://e.com/a.csv", "", "lean_file_read"),
            ("https://e.com/a.json", "", "lean_file_read"),
        ] {
            let k = download_kind(url, ct).expect(url);
            assert!(k.hint.contains(want), "{url}: hint was {:?}", k.hint);
        }
    }

    #[test]
    fn html_is_never_treated_as_a_download() {
        // A `.md`/`.txt` path that actually renders a page must still scrape,
        // or the generalization would break ordinary docs URLs.
        assert_eq!(download_kind("https://e.com/guide.md", "text/html"), None);
        assert_eq!(download_kind("https://e.com/a.txt", "text/html"), None);
        assert_eq!(
            download_kind("https://e.com/page", "application/xhtml+xml"),
            None
        );
    }

    #[test]
    fn unreadable_types_are_still_refused() {
        // The allowlist stays an allowlist: nothing downstream can read these,
        // so saving one would only leave junk on the user's disk.
        for (url, ct) in [
            ("https://e.com/a.zip", "application/zip"),
            ("https://e.com/setup.exe", "application/octet-stream"),
            ("https://e.com/a.mp4", "video/mp4"),
            ("https://e.com/a.png", "image/png"),
            ("https://e.com/thing", "application/octet-stream"),
        ] {
            assert_eq!(download_kind(url, ct), None, "{url} must stay refused");
        }
    }

    #[test]
    fn a_query_string_does_not_hide_the_extension() {
        // `web_scrape` strips query/fragment before calling in; this pins that
        // the extension reader agrees with that contract.
        assert_eq!(
            url_extension("https://e.com/a/report.csv"),
            Some("csv".into())
        );
        assert_eq!(url_extension("https://e.com/a/report"), None);
        // A dotted path segment with no real extension must not be mistaken
        // for one.
        assert_eq!(url_extension("https://e.com/v1.2/data"), None);
    }

    /// Two different sources whose URLs end in the same path segment must not
    /// share a cache file. They used to, silently: the second scrape
    /// overwrote the first, and a model reading both back got the same
    /// document twice.
    #[test]
    fn download_cache_names_do_not_collide_across_sources() {
        let a = download_cache_filename_for("https://a.com/docs/report.pdf", "pdf");
        let b = download_cache_filename_for("https://b.com/2024/report.pdf", "pdf");
        let c = download_cache_filename_for("https://a.com/other/report.pdf", "pdf");
        assert_ne!(a, b, "different hosts must not share a cache file");
        assert_ne!(
            a, c,
            "different paths on one host must not share one either"
        );

        // Still recognisable, and still ends in .pdf so the extension-based
        // handling downstream is unchanged.
        for name in [&a, &b, &c] {
            assert!(
                name.ends_with("report.pdf"),
                "{name} should keep its readable tail"
            );
        }

        // Same URL twice is the same file — this is a cache, not a
        // scatter-gun.
        assert_eq!(
            a,
            download_cache_filename_for("https://a.com/docs/report.pdf", "pdf")
        );
        // Different query strings must not collide on the same cache file.
        let q1 = download_cache_filename_for("https://a.com/file?id=1", "pdf");
        let q2 = download_cache_filename_for("https://a.com/file?id=2", "pdf");
        assert_ne!(
            q1, q2,
            "different query strings must not share a cache file"
        );
    }

    #[test]
    fn download_filename_suffixes_windows_reserved_stems() {
        // `CON.pdf`/`NUL.pdf`/`COM1.pdf` are device names on Windows, not
        // files — the stem must be suffixed (audit #125).
        assert_eq!(
            download_filename_for("https://e.com/CON", "pdf"),
            "CON_.pdf"
        );
        assert_eq!(
            download_filename_for("https://e.com/con.pdf", "pdf"),
            "con_.pdf"
        );
        assert_eq!(
            download_filename_for("https://e.com/NUL.pdf", "pdf"),
            "NUL_.pdf"
        );
        assert_eq!(
            download_filename_for("https://e.com/COM1.pdf", "pdf"),
            "COM1_.pdf"
        );
        assert_eq!(
            download_filename_for("https://e.com/lpt9.pdf", "pdf"),
            "lpt9_.pdf"
        );
        // Merely starting with a reserved stem is fine.
        assert_eq!(
            download_filename_for("https://e.com/CONSOLE.pdf", "pdf"),
            "CONSOLE.pdf"
        );
        assert_eq!(
            download_filename_for("https://e.com/contact.pdf", "pdf"),
            "contact.pdf"
        );
        // The guard must hold for every newly-saveable type too, not just pdf.
        assert_eq!(
            download_filename_for("https://e.com/CON", "json"),
            "CON_.json"
        );
        assert_eq!(
            download_filename_for("https://e.com/aux.csv", "csv"),
            "aux_.csv"
        );
    }

    #[test]
    fn deep_dom_does_not_overflow_the_stack() {
        // ~20k nested elements: the recursive serializer this replaced
        // aborted the process on input like this (audit #113). Shallow
        // content must still extract; content past the depth cap is clipped.
        let mut html = String::from("<html><body><article><p>shallow text</p>");
        for _ in 0..20_000 {
            html.push_str("<div>");
        }
        html.push_str("deep needle");
        for _ in 0..20_000 {
            html.push_str("</div>");
        }
        html.push_str("</article></body></html>");

        let (md, _) = extract_markdown(&html, false, false).expect("must return, not abort");
        assert!(md.contains("shallow text"), "shallow content lost: {md}");
        assert!(
            !md.contains("deep needle"),
            "content past the depth cap must be clipped"
        );
    }

    #[tokio::test]
    async fn read_body_capped_rejects_oversized_bodies() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // One-shot loopback HTTP server (hermetic; no external network).
        async fn serve_once(body: Vec<u8>, with_content_length: bool) -> String {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut req = [0u8; 4096];
                let _ = sock.read(&mut req).await;
                let head = if with_content_length {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    )
                } else {
                    "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_string()
                };
                sock.write_all(head.as_bytes()).await.unwrap();
                sock.write_all(&body).await.unwrap();
            });
            format!("http://{addr}/")
        }

        // Content-Length pre-check path.
        let url = serve_once(vec![b'x'; 64 * 1024], true).await;
        let resp = reqwest::Client::new().get(url).send().await.unwrap();
        assert!(matches!(
            read_body_capped(resp, 1024).await,
            Err(BodyReadError::TooLarge)
        ));

        // Streaming path: no Content-Length header to pre-check.
        let url = serve_once(vec![b'x'; 64 * 1024], false).await;
        let resp = reqwest::Client::new().get(url).send().await.unwrap();
        assert!(matches!(
            read_body_capped(resp, 1024).await,
            Err(BodyReadError::TooLarge)
        ));

        // A small body passes through whole.
        let url = serve_once(b"hello body".to_vec(), true).await;
        let resp = reqwest::Client::new().get(url).send().await.unwrap();
        assert_eq!(read_body_capped(resp, 1024).await.unwrap(), b"hello body");
    }

    #[test]
    fn markdown_to_text_strips_headings_emphasis_links_lists_and_tables() {
        let md = "# Big Title\n\nSome **bold** and *italic* text with a [link](https://e.com/a).\n\n- one\n- two\n\n| A | B |\n|---|--:|\n| 1 | 2 |\n```\nignore\n```";
        let text = markdown_to_text(md);
        assert!(text.contains("Big Title"), "heading text kept, got: {text}");
        assert!(!text.contains('#'));

        assert!(
            text.contains("Some bold and italic text with a link"),
            "got: {text}"
        );
        assert!(!text.contains("https://e.com/a"), "link url leaked");
        assert!(!text.contains("**"));
        assert!(!text.contains('|'), "table pipes leaked: {text}");
        assert!(!text.contains("```"), "code fence leaked");
        assert!(text.contains("ignore"), "fence content should remain");

        let lower = text.lines().map(str::trim).collect::<Vec<_>>();
        assert!(
            lower.contains(&"A   B"),
            "table header not rendered: {lower:?}"
        );
        assert!(
            lower.contains(&"1   2"),
            "table row not rendered: {lower:?}"
        );
    }

    #[test]
    fn render_text_mode_returns_plain_text_instead_of_markdown() {
        let html = "<html><body><article><h1>Hello</h1><p>Tail text.</p></article></body></html>";

        let out_md = render_scrape_result(
            html,
            "u",
            "u",
            "text/html",
            None,
            "markdown",
            0,
            None,
            false,
            false,
        );
        let vm: Value = serde_json::from_str(&out_md).unwrap();
        assert_eq!(vm["status"], "success");
        assert!(
            vm["data"].as_str().unwrap().contains("# Hello"),
            "md mode keeps heading marker"
        );

        let out_text = render_scrape_result(
            html,
            "u",
            "u",
            "text/html",
            None,
            "text",
            0,
            None,
            false,
            false,
        );
        let vt: Value = serde_json::from_str(&out_text).unwrap();
        assert_eq!(vt["status"], "success");
        let data = vt["data"].as_str().unwrap();
        assert!(data.contains("Hello"), "heading text kept: {data}");
        assert!(data.contains("Tail text."), "body kept: {data}");
        assert!(
            !data.contains('#'),
            "heading marker stripped in text mode: {data}"
        );
    }

    const SPA_PARA: &str = "The harbour authority reported that container volumes rose for the \
        third straight quarter, driven by new transshipment contracts. Analysts expect the \
        trend to continue as two additional berths open next spring.";

    #[test]
    fn a_javascript_shell_is_read_from_its_embedded_state() {
        let state = serde_json::json!({"page": {"title": "Volumes rise", "body": SPA_PARA}});
        let html = format!(
            "<html><head><title>Ports</title></head><body><div id=root>Loading…</div>\
             <script>window.__INITIAL_STATE__ = {state};</script></body></html>"
        );
        let out = render_scrape_result(
            &html,
            "https://p.org/a",
            "https://p.org/a",
            "text/html",
            None,
            "markdown",
            0,
            None,
            false,
            false,
        );
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["status"], "success", "{out}");
        assert_eq!(v["metadata"]["extracted_from"], "script-data");
        assert_eq!(v["metadata"]["title"], "Ports");
        assert!(v["data"].as_str().unwrap().contains("transshipment"));
    }

    #[test]
    fn a_full_dom_extraction_is_not_replaced_by_embedded_data() {
        let body = format!("<p>{SPA_PARA}</p>").repeat(4);
        let state = serde_json::json!({"teaser": "Something else entirely, written as a sentence that is long enough to count as prose for the walker."});
        let html = format!(
            "<html><body><article>{body}</article><script>window.s = {state};</script></body></html>"
        );
        let out = render_scrape_result(
            &html,
            "u",
            "u",
            "text/html",
            None,
            "markdown",
            0,
            None,
            false,
            false,
        );
        let v: Value = serde_json::from_str(&out).unwrap();
        assert!(v["metadata"].get("extracted_from").is_none(), "{out}");
        assert!(!v["data"].as_str().unwrap().contains("Something else"));
    }

    #[test]
    fn document_candidates_land_in_metadata_or_on_the_error() {
        let docs = vec![crate::discover::DocCandidate {
            url: "https://p.org/r.pdf".into(),
            label: "Report".into(),
            source: "link",
            file_type: Some("pdf"),
        }];
        let ok = attach_documents(success_response(json!("x"), None, false, None), &docs);
        let v: Value = serde_json::from_str(&ok).unwrap();
        assert_eq!(
            v["metadata"]["document_candidates"][0]["url"],
            "https://p.org/r.pdf"
        );
        assert!(v["message"].as_str().unwrap().contains("lean_web_scrape"));

        let err = attach_documents(
            error_response(
                "SCRAPE_PAYWALL",
                "Paywalled.",
                None,
                Some("Look elsewhere."),
            ),
            &docs,
        );
        let v: Value = serde_json::from_str(&err).unwrap();
        assert_eq!(v["status"], "error");
        assert_eq!(v["document_candidates"][0]["file_type"], "pdf");
        assert!(v["hint"].as_str().unwrap().ends_with("Look elsewhere."));

        let none = success_response(json!("x"), None, false, None);
        assert_eq!(attach_documents(none.clone(), &[]), none);
    }

    #[test]
    fn an_archived_copy_says_so_and_when() {
        let out = mark_source(
            success_response(json!("x"), None, false, Some(json!({"url": "u"}))),
            "wayback",
            "https://web.archive.org/web/2024id_/u",
            Some(("Archived copy from 2024-01-31.", "2024-01-31")),
        );
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["metadata"]["source"], "wayback");
        assert_eq!(v["metadata"]["snapshot_date"], "2024-01-31");
        assert_eq!(v["metadata"]["url"], "u");
        assert!(v["message"].as_str().unwrap().starts_with("Archived copy"));
    }

    #[test]
    fn thinness_and_lengths_read_from_the_envelope() {
        let thin = success_response(
            json!("x"),
            None,
            false,
            Some(json!({"char_count_total": 120})),
        );
        let full = success_response(
            json!("x"),
            None,
            false,
            Some(json!({"char_count_total": 5000})),
        );
        let err = error_response("SCRAPE_EMPTY", "e", None, None);
        assert!(thin_success(&thin));
        assert!(!thin_success(&full));
        assert!(!thin_success(&err));
        assert_eq!(success_len(&full), 5000);
        assert_eq!(success_len(&err), 0);
        assert_eq!(error_code(&err).as_deref(), Some("SCRAPE_EMPTY"));
        assert_eq!(error_code(&full), None);
    }

    #[test]
    fn an_address_copied_out_of_text_loses_what_came_with_it() {
        let tidy = |u: &str| tidied_url(u);
        assert_eq!(
            tidy("https://a.org/x).").as_deref(),
            Some("https://a.org/x")
        );
        assert_eq!(
            tidy("https://a.org/x?utm_source=b&id=3").as_deref(),
            Some("https://a.org/x?id=3")
        );
        assert_eq!(tidy("https://a.org/Mercury_(planet)"), None);
        assert_eq!(tidy("https://a.org/x"), None);
        assert_eq!(tidy("https://a.org"), None);
    }

    #[test]
    fn a_failed_read_offers_what_the_searches_hold() {
        let failed = error_response("SCRAPE_HTTP_ERROR", "HTTP 403", None, Some("try a search"));
        let none = add_leads(failed.clone(), Default::default());
        assert_eq!(none, failed);
        let leads = crate::search::Leads {
            excerpt: Some("the figure was 12%".into()),
            others: vec![("Other".into(), "https://b.org/".into())],
        };
        let v: Value = serde_json::from_str(&add_leads(failed, leads)).unwrap();
        assert_eq!(v["error_code"], "SCRAPE_HTTP_ERROR");
        assert_eq!(v["search_excerpt"], "the figure was 12%");
        assert_eq!(v["other_results"][0]["url"], "https://b.org/");
        assert!(v["hint"].as_str().unwrap().contains("other_results"));
        assert!(!v["hint"].as_str().unwrap().contains("try a search"));
    }

    #[test]
    fn a_snapshot_address_gives_its_date() {
        use crate::alternates::{wayback_latest, wayback_timestamp};
        let at = "https://web.archive.org/web/20240131120000id_/https://a.org/x";
        assert_eq!(wayback_timestamp(at).as_deref(), Some("20240131120000"));
        assert_eq!(wayback_timestamp(&wayback_latest("https://a.org/x")), None);
    }

    #[test]
    fn the_fullest_article_wins_over_a_leading_card() {
        let story = format!("<p>{SPA_PARA}</p>").repeat(3);
        let html = format!(
            "<html><body><article><h3>Related: last year's report</h3><p>Short card.</p></article>\
             <article><h1>Volumes rise</h1>{story}</article></body></html>"
        );
        let (md, _) = extract_markdown(&html, false, false).unwrap();
        assert!(md.contains("Volumes rise"), "{md}");
        assert!(!md.contains("Short card"), "{md}");
    }

    #[test]
    fn a_thin_article_gives_way_to_a_fuller_main() {
        let story = format!("<p>{SPA_PARA}</p>").repeat(3);
        let html = format!(
            "<html><body><main><section>{story}</section>\
             <aside><article><p>Card.</p></article></aside>\
             <div><article><p>Another small card, but outside the aside.</p></article></div></main></body></html>"
        );
        let (md, _) = extract_markdown(&html, false, false).unwrap();
        assert!(md.contains("transshipment"), "{md}");
    }
}

/// Counts a 404 on `url`'s host and returns `(host, count)` from the third
/// within half an hour. In the A/B benchmark one run guessed 30 drugs.com
/// addresses in a row, each a model round trip; the plain "try a search"
/// hint never stopped it.
fn guessed_misses(url: &str) -> Option<(String, u32)> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};
    /// By chat and site: when the last miss was, and how many.
    type Misses = HashMap<(String, String), (Instant, u32)>;
    static MISSES: OnceLock<Mutex<Misses>> = OnceLock::new();
    const WINDOW: Duration = Duration::from_secs(30 * 60);
    const MAX_ENTRIES: usize = 256;
    let host = reqwest::Url::parse(url)
        .ok()?
        .host_str()?
        .to_ascii_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host).to_string();
    let chat = crate::config::current().chat.clone().unwrap_or_default();
    let mut map = MISSES.get_or_init(Default::default).lock().ok()?;
    let now = Instant::now();
    map.retain(|_, (first, _)| now.duration_since(*first) < WINDOW);
    let key = (chat, host.clone());
    if !map.contains_key(&key) && map.len() >= MAX_ENTRIES {
        if let Some(oldest) = map
            .iter()
            .min_by_key(|(_, (first, _))| *first)
            .map(|(k, _)| k.clone())
        {
            map.remove(&oldest);
        }
    }
    let entry = map.entry(key).or_insert((now, 0));
    entry.1 += 1;
    (entry.1 >= 3).then_some((host, entry.1))
}

#[cfg(test)]
mod guessed_misses_tests {
    #[test]
    fn the_third_missing_page_on_a_site_says_stop_guessing() {
        let host = "https://www.example-misses.test/";
        assert!(super::guessed_misses(&format!("{host}a")).is_none());
        assert!(super::guessed_misses(&format!("{host}b")).is_none());
        let (h, n) = super::guessed_misses(&format!("{host}c")).unwrap();
        assert_eq!((h.as_str(), n), ("example-misses.test", 3));
        assert!(super::guessed_misses("https://other-misses.test/x").is_none());
    }
}
