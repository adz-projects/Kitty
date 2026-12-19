//! Plain-function document tool bodies, shared with `kitty-tools` (which
//! re-exports them and adds the MCP-only tools around them).

pub mod excel;
pub mod fs;
pub mod image;
pub mod pdf;
pub mod pdf_layout;
pub mod viz;

use std::path::PathBuf;

/// `~/.cache/lean-goose-mcp` — same directory the retired `replacement-mcp`
/// used, kept byte-identical so existing users' cached scrapes and
/// scratchpad data aren't orphaned by the port.
///
/// Resolved through `paths::home_dir`, not `dirs::home_dir` directly, for two
/// reasons. It picks up the `KITTY_PLUGIN_HOME` override, which is the only
/// thing that makes this directory writable on Android. And it agrees with
/// the boundary check: `paths::home_dir` prefers `%USERPROFILE%`/`$HOME` over
/// `dirs`, so when those disagreed, `cache::ensure_within_home` rejected this
/// crate's *own* cache directory as being outside home.
///
/// A `None` home yields a relative placeholder. That is not a usable cache
/// location, and deliberately so: every tool that touches this path runs it
/// through `path_within_allowed` first, which rejects when home is
/// undeterminable, so the tools fail cleanly instead of writing somewhere
/// arbitrary.
pub fn cache_dir() -> PathBuf {
    crate::paths::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".cache")
        .join("lean-goose-mcp")
}

/// The downloads folder the cache tools work in: for a call the engine filed
/// under a chat, that chat's own (`config::InProcessConfig::chat_dir`), where
/// kitty-web saves what the chat downloaded; [`cache_dir`] otherwise. The
/// extracted-document cache (`doc_store`) stays in [`cache_dir`]: it is
/// keyed by a file's fingerprint and no tool lists it.
pub fn downloads_dir() -> PathBuf {
    match crate::config::current().chat_dir() {
        Some(chat) => chat.join("downloads"),
        None => cache_dir(),
    }
}
