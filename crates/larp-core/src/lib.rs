//! Shared plumbing for every larp crate and tool.
//!
//! * [`config`]: where the user's files live (never where the repository
//!   would pick them up).
//! * [`policy`]: the runtime half of rule #1, refusing to write
//!   game-derived data where git would pick it up.
//! * [`logging`]: one tracing setup for all binaries.

pub mod config;
pub mod logging;
pub mod policy;
pub mod wine;

pub use config::Config;
pub use policy::{PolicyError, check_outside_repo, ensure_outside_repo};
