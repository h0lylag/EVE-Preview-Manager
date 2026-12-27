//! Hotkey listener public API
//!
//! This module provides the public API for hotkey detection.
//! Re-exports shared types and functions from backend-specific modules.

use anyhow::Result;
use ipc_channel::ipc::IpcSender;
use tracing::{error, warn};

use crate::common::ipc::DaemonMessage;
use crate::config::HotkeyBinding;
use crate::input::evdev_backend;

/// Hotkey command sent from input listeners to the main daemon loop
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CycleCommand {
    /// Cycle forward in the specified group
    Forward(String),
    /// Cycle backward in the specified group
    Backward(String),
    /// Cycle forward through logged-out clients without remembered character identity
    LoggedOutUnidentifiedForward,
    /// Cycle backward through logged-out clients without remembered character identity
    LoggedOutUnidentifiedBackward,
    /// Triggered when a character-specific hotkey is pressed, carrying its binding configuration for context
    CharacterHotkey(HotkeyBinding),
    /// Triggered when a profile switch hotkey is pressed
    ProfileHotkey(HotkeyBinding),
    /// Triggered when the toggle skip hotkey is pressed
    ToggleSkip,
    /// Triggered when the toggle previews hotkey is pressed (ephemeral)
    TogglePreviews,
}

/// A wrapper around CycleCommand that includes an X server timestamp for user activity
#[derive(Debug, Clone)]
pub struct TimestampedCommand {
    pub command: CycleCommand,
    /// X server time in milliseconds, wrapping at 32 bits; never Unix time.
    /// X11 input uses event time; evdev samples server time when handling the hotkey.
    pub timestamp: u32,
}

/// Show a shortcut problem in the Manager. The daemon keeps running and sending heartbeats
/// without its input listeners, so nothing else would reveal it.
pub fn report_input_problem(status_tx: &IpcSender<DaemonMessage>, message: String) {
    error!("{message}");
    if let Err(error) = status_tx.send(DaemonMessage::Error(message)) {
        warn!(%error, "Failed to report a shortcut problem to the Manager");
    }
}

/// Print helpful error message if evdev permissions are missing
pub fn print_permission_error() {
    evdev_backend::print_permission_error()
}

/// List available input devices from /dev/input/by-id/
/// Used for the evdev backend's device selector
pub fn list_input_devices() -> Result<Vec<(String, String)>> {
    evdev_backend::list_input_devices()
}
