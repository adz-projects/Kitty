//! Working on remote servers over SSH, with the user's own OpenSSH client.
//!
//! - [`hosts`]: which servers Kitty works on (aliases in `~/.ssh/config`) and
//!   how sudo works on each.
//! - [`setup`]: Settings → Remote hosts' "Add remote host": Kitty's key, the
//!   server's host key, the key on the server, the config entry, a test.
//! - [`readonly`]: whether a command only looks, so it can run unasked.
//! - [`run`]: running a command or an uploaded script.
//!
//! The chat side, `/ssh`, is `bigtiny::ssh`. Desktop only: Android cannot run
//! the OpenSSH programs, and [`exe::available`] says so there.

pub mod diff;
pub mod exe;
pub mod hosts;
pub mod readonly;
pub mod run;
pub mod setup;
