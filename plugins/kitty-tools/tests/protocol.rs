//! Protocol test — pins the exact tool surface `kitty-tools` exposes.
//!
//! This is the test protecting adaptive-pathway's bandit state (see the base
//! plan's "Critical constraint: tool names are load-bearing" section): the
//! Thompson bandit buckets tools by the literal name string
//! (`mmh3.hash(name, seed=137) % 64`), and both `edges.semantic_primitive`
//! and `action_history.action_name` key on it too. Renaming any entry below
//! silently orphans everything learned about that tool. Do not "tidy" this
//! array — a hard-coded sorted list is the point.

use kitty_tools::server::KittyToolsServer;

/// All 24 always-on tools this server exposes, sorted (**23 on Android**,
/// where `lean_shell` is compiled out), plus 4 more
/// (`generate_accessible_table`/`generate_accessible_svg`/
/// `generate_accessible_chart`/`generate_accessible_mermaid`) when
/// `KITTY_VIZ_ENABLED=1`. `lean_word_*`
/// and the Excel/PDF tools (`lean_excel_*`/`lean_pdf_*`) from the retired
/// `kitty-docs-web`, plus shell, workspace, 5 file tools, 4 cache tools, 4
/// scratchpad tools, and the 2 document-handle tools
/// (`lean_doc_read_chunk`/`lean_doc_search`) that read from the extract-once
/// cache every paged reader now writes into (`src/doc_store.rs`). Those two
/// are new names, so they start cold in adaptive-pathway's bandit — the same
/// accepted cost as the retirements noted above, not a regression.
///
/// Web search (`brave_mcp_search`, formerly gated here on `BRAVE_API_KEY`)
/// moved to the Rust `kitty-web` process as the merged, count-tiered
/// `lean_web_search`/`lean_web_search_read_chunk` — see `docs/VERSIONS.md`.
/// Along with the retirement of `lean_fallback_web_search`, this resets
/// adaptive-pathway's learned bandit state for those two old tool names —
/// expected fallout of the merge, not a regression (see this file's header
/// note on why tool names are load-bearing).
///
/// `generate_accessible_table`/`generate_accessible_svg` are the two frozen
/// viz names; `generate_accessible_chart` is new as of the viz rebuild that
/// replaced three static-clipart diagram types with data-driven layouts and
/// added chart/tree support — it starts cold in the bandit, the same
/// accepted cost as the retirement above.
const ALWAYS_ON_TOOLS: &[&str] = &[
    "lean_analyze_workspace",
    "lean_cache_list",
    "lean_doc_read_chunk",
    "lean_doc_search",
    "lean_excel_inspect",
    "lean_excel_read_rows",
    "lean_excel_write",
    "lean_file_append",
    "lean_file_read",
    "lean_file_replace_lines",
    "lean_file_replace_str",
    "lean_file_search",
    "lean_file_write",
    "lean_office_check",
    "lean_pdf_read_outline",
    "lean_pdf_read_text",
    "lean_read_image",
    // Compiled out on Android — `server.rs` gates the registration with the
    // same `cfg`, because an app-sandbox shell backed by toybox isn't a
    // useful `lean_shell` for a model to drive. The gate has to be repeated
    // here or this list asserts a surface the server never advertises there,
    // and the suite fails on a target it has nothing to say about
    // (docs/ANDROID.md §2.4).
    #[cfg(not(target_os = "android"))]
    "lean_shell",
    // `lean_shell_ro` is gone: one shell, judged per call by the engine,
    // which grants a specialist allowed `lean_shell_ro` its reads only.
    "lean_word_read_outline",
    "lean_word_read_text",
    "lean_word_write_doc",
];

// Only one env-gated axis remains (`KITTY_VIZ_ENABLED`) now that Brave search
// left this crate, so the previous brave+viz race (splitting this into two
// `#[test]` fns used to leak one test's env change into the other's
// assertion window) no longer applies — kept as a single test anyway since
// there's no benefit to splitting it further.
#[test]
fn tool_surface_matches_env_gating() {
    unsafe {
        std::env::remove_var("KITTY_VIZ_ENABLED");
    }

    let server = KittyToolsServer::new();
    let mut always_on: Vec<String> = ALWAYS_ON_TOOLS.iter().map(|s| s.to_string()).collect();
    always_on.sort();
    assert_eq!(
        server.tool_names(),
        always_on,
        "always-on tools must be exactly ALWAYS_ON_TOOLS with no env set"
    );

    unsafe {
        std::env::set_var("KITTY_VIZ_ENABLED", "1");
    }

    let server = KittyToolsServer::new();
    let mut with_extras = always_on.clone();
    with_extras.push("generate_accessible_table".to_string());
    with_extras.push("generate_accessible_svg".to_string());
    with_extras.push("generate_accessible_chart".to_string());
    with_extras.push("generate_accessible_mermaid".to_string());
    with_extras.sort();
    assert_eq!(
        server.tool_names(),
        with_extras,
        "viz tools must join once KITTY_VIZ_ENABLED is set"
    );

    unsafe {
        std::env::remove_var("KITTY_VIZ_ENABLED");
        std::env::set_var("KITTY_DOCINDEX_ENABLED", "1");
    }

    let server = KittyToolsServer::new();
    let mut with_docs = always_on.clone();
    with_docs.extend(["doc_find", "doc_open", "doc_read"].map(String::from));
    with_docs.sort();
    assert_eq!(
        server.tool_names(),
        with_docs,
        "the document-index tools must join once KITTY_DOCINDEX_ENABLED is set"
    );

    unsafe {
        std::env::remove_var("KITTY_DOCINDEX_ENABLED");
    }
}
