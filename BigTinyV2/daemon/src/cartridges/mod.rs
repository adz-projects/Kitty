//! Cartridges: declarative commands the engine loads, validates and runs
//! (`docs/CARTRIDGES.md`).
//!
//! A cartridge names a slash command, the variants it can run, and each
//! variant's stages: which session a turn goes to, with which persona,
//! prompt, tools and limits. Apps list the commands and start runs; adding a
//! command is adding a cartridge, not code in every app.
//!
//! [`spec`] parses and validates one; [`registry`] holds the built-ins
//! compiled into the engine and each app's own.

pub mod registry;
pub mod spec;
