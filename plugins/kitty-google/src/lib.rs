//! Google in Kitty, on Google's own MCP servers (`docs/GOOGLE_PLAN.md`).
//!
//! - [`client`] calls the servers, and shows their approval forms to whoever
//!   can put them in front of a person;
//! - [`oauth`] signs an account in and keeps its access current;
//! - [`scopes`] says which permissions a service needs;
//! - [`read`] searches and reads, and cuts Google's replies to size;
//! - [`write`] tells what a change would touch and who would notice it.
//!
//! What a model may do with an account is not decided here: that is the
//! engine's (`agent/access.rs`).

pub mod client;
pub mod oauth;
pub mod read;
pub mod scopes;
mod secret;
#[cfg(test)]
mod testing;
pub mod write;

pub use secret::Secret;
