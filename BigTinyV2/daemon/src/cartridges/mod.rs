//! Cartridges: declarative commands the engine loads, validates and runs
//! (`docs/CARTRIDGES.md`).
//!
//! A cartridge names a slash command, the variants it can run, and each
//! variant's stages: which session a turn goes to, with which persona,
//! prompt, tools and limits. Apps list the commands and start runs; adding a
//! command is adding a cartridge, not code in every app.
//!
//! [`spec`] parses and validates one; [`registry`] holds the built-ins
//! compiled into the engine and each app's own; [`resolve`] picks the
//! variant a request runs; [`runner`] runs it; [`server`] is the routes.

pub mod registry;
pub mod resolve;
pub mod runner;
pub mod server;
pub mod spec;
