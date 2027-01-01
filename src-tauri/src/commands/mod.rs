//! `#[tauri::command]` handlers, grouped into domain submodules. Every command
//! returns `Result<T, String>` with user-safe messages; details are logged
//! with `tracing`, not surfaced to the webview.
//!
//! This used to be one 1141-line file (Stage-1 close-out split it up); each
//! submodule below owns one domain, and this file just re-exports everything
//! so existing `commands::<fn>` call sites (notably `lib.rs`'s
//! `generate_handler!` list) keep working unchanged.

mod adaptive_pathway;
mod config;
mod decider;
mod file;
mod folders;
mod google;
mod incoming;
mod logs;
mod mcp_servers;
mod memorabilia;
mod memory;
mod models;
mod overnight;
mod provider;
mod resume;
mod cartridges;
mod schedule;
mod ssh;
mod scheduled_tasks;
// Win32 GDI desktop capture — see `crate::screenshot` (docs/ANDROID.md §2.5).
mod export;
#[cfg(windows)]
mod screenshot;
mod session;
mod setup;
mod setups;
mod specialists;
mod tidy;
mod v1_import;
mod window;

pub use adaptive_pathway::*;
pub use config::*;
pub use decider::*;
pub use export::*;
pub use file::*;
pub use folders::*;
pub use google::*;
pub use incoming::*;
pub use logs::*;
pub use mcp_servers::*;
pub use memorabilia::*;
pub use memory::*;
pub use models::*;
pub use overnight::*;
pub use provider::*;
pub use resume::*;
pub use cartridges::*;
pub use schedule::*;
pub use ssh::*;
pub use scheduled_tasks::*;
#[cfg(windows)]
pub use screenshot::*;
pub use session::*;
pub(crate) use session::fresh_chat_folder;
pub use setup::*;
pub use setups::*;
pub use specialists::*;
pub use tidy::*;
pub use v1_import::*;
pub use window::*;
