//! Prototype document index: any long document becomes a map (author or
//! generated sections), numbered passages and pattern indexes, read through
//! three MCP tools; Markdown drafts are written by section and exported to
//! Word through two more. See docs/DOCUMENT_INDEX.md and
//! docs/DOCUMENT_WRITING.md.
//!
//! kitty-tools serves the three reading tools through [`library`], without
//! the `server` feature: the stdio server, the writing tools and the CLI.

pub mod blocks;
pub mod convert;
pub mod document;
pub mod index;
pub mod library;
pub mod render;
#[cfg(feature = "server")]
pub mod server;
#[cfg(feature = "server")]
pub mod store;
pub mod structure;
pub mod text;
pub mod tiling;
#[cfg(feature = "server")]
pub mod write;
