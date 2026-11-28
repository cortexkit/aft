pub use aft_shell::agent_child_env::*;

#[doc(hidden)]
pub mod coauthor;

#[cfg(all(test, unix))]
mod tests;
