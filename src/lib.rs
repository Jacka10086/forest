//! Manage local Git repositories and worktrees declared with Nix.
//!
//! The Cargo package is `forest-cli`; the Rust crate and executable are both
//! named `forest`. Library calls are synchronous. They use Git and Nix directly,
//! without starting a Forest process or requiring a Tokio runtime.
//!
//! ```no_run
//! use forest::{Action, Ground};
//!
//! fn main() -> forest::Result<()> {
//!     let ground = Ground::open("./work")?;
//!     let plan = ground.plan()?;
//!     for change in &plan.changes {
//!         if let Action::Create { branch, .. } = &change.action {
//!             println!("{}: create {branch}", change.id);
//!         }
//!     }
//!     Ok(())
//! }
//! ```
//!
//! Use [`Ground::apply`] explicitly to change the workspace. It recomputes the
//! operations rather than blindly executing an earlier preview. Only open
//! trusted declarations: they can name checkout paths outside the workspace.
//! Standalone `forest.nix` files require Nix with `nixpkgs/lib` available via
//! `NIX_PATH` or `FOREST_NIXPKGS_LIB`. Managed Grounds use their installed snapshot.

mod api;
mod command;
mod error;
mod git;
mod ground;
mod job;
mod layout;
mod plan;
mod progress;
mod registry;
mod util;
mod version;
mod workspace;

pub use api::{Backend, Ground, Leaf, RepositoryMetadata, Tree, Worktree};
pub use plan::{Action, Change, Plan};

/// Fallible Forest operation with context for Git, Nix and filesystem errors.
pub type Result<T> = anyhow::Result<T>;

// Private protocol with this package's binary. Argument parsing and process
// exit stay in the binary; consumers use Ground, not CLI output or exit codes.
#[doc(hidden)]
pub use command::run as run_cli;
