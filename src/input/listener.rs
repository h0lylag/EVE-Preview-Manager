//! What the shortcut listeners share: the shortcuts to watch for and the commands they send.

use std::collections::HashSet;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};

use ipc_channel::ipc::IpcSender;
use tracing::{error, warn};

use crate::common::ipc::DaemonMessage;
use crate::common::types::SourceIdentity;
use crate::config::HotkeyBinding;

/// Keys to watch for, and what they do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shortcut {
    pub binding: HotkeyBinding,
    pub command: HotkeyCommand,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HotkeyCommand {
    CycleGroup {
        name: String,
        direction: CycleDirection,
    },
    /// Cycle through the logged-out clients that never had a character
    CycleUnidentified(CycleDirection),
    /// Switch to the next of these sources, which share one shortcut
    ActivateSources(Vec<SourceIdentity>),
    /// Ask the Manager for the named profile
    SwitchProfile(String),
    ToggleSkip,
    /// Hide or show all previews until the daemon stops
    TogglePreviews,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CycleDirection {
    Forward,
    Backward,
}

/// A command with the X server time of the key press behind it
#[derive(Debug, Clone)]
pub struct TimestampedCommand {
    pub command: HotkeyCommand,
    /// X server time in milliseconds, wrapping at 32 bits; never Unix time.
    /// X11 input uses event time; evdev samples server time when handling the hotkey.
    pub timestamp: u32,
}

/// The windows on which the focus counts as being on a tracked source
pub type AllowedWindows = Arc<RwLock<HashSet<u32>>>;

/// How the X11 listener tells whether a tracked source has the focus.
#[derive(Debug, Clone)]
pub enum FocusGate {
    /// Compare the X11 input focus with these windows and their descendants.
    TrackedWindows(AllowedWindows),
    /// The daemon follows the focus itself and keeps this flag current (KWin previews, where
    /// clients have no X11 window ids).
    Flag(Arc<AtomicBool>),
}

/// Show a shortcut problem in the Manager. The daemon keeps running and sending heartbeats
/// without its input listeners, so nothing else would reveal it.
pub fn report_input_problem(status_tx: &IpcSender<DaemonMessage>, message: String) {
    error!("{message}");
    if let Err(error) = status_tx.send(DaemonMessage::Error(message)) {
        warn!(%error, "Failed to report a shortcut problem to the Manager");
    }
}
