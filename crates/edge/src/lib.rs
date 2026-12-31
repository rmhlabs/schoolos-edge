//! SchoolOS Edge: the on-LAN connector between a school's terminals and the
//! SchoolOS cloud.
//!
//! Edge connects **out only**: one HTTPS long-poll to `api.<base>` carries
//! status, command results and new commands; terminals are reached only on
//! the LAN through per-protocol drivers. Punches are buffered in SQLite before
//! upload, so the service survives restarts and days offline.

pub mod buffer;
pub mod cloud;
pub mod commands;
pub mod diagnostics;
pub mod digest;
pub mod discovery;
pub mod drivers;
pub mod listener;
pub mod machine;
pub mod retry;
pub mod runtime;
pub mod service;
pub mod state;
pub mod sync_loop;
pub mod update;
pub mod worker;
pub mod xmlconv;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// How long a successful sync may take before the update-verification watchdog
/// rolls a just-applied release back.
pub const UPDATE_VERIFY_WINDOW: std::time::Duration = std::time::Duration::from_secs(600);

/// The daemon entry point shared by `schoolos-edge run` and the Windows
/// service. Opens the state dir, requires a pairing token, and runs until
/// the process is signalled.
pub async fn daemon_entry() -> Result<(), String> {
    let state = state::StateDir::open().map_err(|e| e.to_string())?;
    sync_loop::daemon(state).await
}
