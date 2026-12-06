//! Typed error definitions for `rig-hidden-desktop-wayland`.

use rig_harness::rig_core::tool::ToolExecutionError;
use thiserror::Error;

/// Errors produced by schema validation, supervision, sway IPC, and the Wayland engine.
#[derive(Debug, Error)]
pub enum DesktopError {
    /// Caller supplied invalid tool arguments or configuration.
    #[error("{0}")]
    InvalidArgs(String),
    /// Operation requires Linux with headless sway.
    #[error("hidden-desktop-wayland requires Linux with headless sway")]
    UnsupportedPlatform,
    /// Desktop supervision, compositor startup, or process management error.
    #[error("{0}")]
    Supervise(String),
    /// Native sway IPC error.
    #[error("{0}")]
    Ipc(String),
    /// Wayland protocol, input, screencopy, or clipboard error.
    #[error("{0}")]
    Wayland(String),
    /// Internal synchronization lock was poisoned.
    #[error("{0} lock poisoned")]
    LockPoisoned(&'static str),
}

impl From<DesktopError> for ToolExecutionError {
    fn from(error: DesktopError) -> Self {
        match error {
            DesktopError::InvalidArgs(msg) => Self::invalid_args(msg),
            other => Self::other(other.to_string()),
        }
    }
}
