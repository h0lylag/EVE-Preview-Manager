//! Hotkey backend abstraction layer
//!
//! Provides a trait-based interface for different hotkey input backends.
//! Currently supports:
//! - X11 XGrabKey (default, secure, no permissions)
//! - evdev raw input (optional, requires input group)

use anyhow::Result;
use std::thread::JoinHandle;
use tokio::sync::mpsc::Sender;

use crate::config::HotkeyBinding;
use crate::input::listener::TimestampedCommand;

/// Capabilities and limitations of a hotkey backend
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct BackendCapabilities {
    /// Can detect modifiers from different physical devices
    /// (e.g., Shift on keyboard + Mouse4 on mouse)
    pub supports_cross_device_modifiers: bool,

    /// Can filter to specific input devices
    pub supports_device_filtering: bool,

    /// Requires special system permissions
    pub requires_permissions: bool,

    /// Human-readable description of permission requirements
    pub permission_description: Option<String>,
}

/// Configuration for hotkey bindings
#[derive(Debug, Clone)]
pub struct HotkeyConfiguration {
    pub cycle_hotkeys: Vec<(crate::input::listener::CycleCommand, HotkeyBinding)>,
    pub character_hotkeys: Vec<HotkeyBinding>,
    pub profile_hotkeys: Vec<HotkeyBinding>,
    pub toggle_skip_key: Option<HotkeyBinding>,
    pub toggle_previews_key: Option<HotkeyBinding>,
}

/// Thread-safe set of allowed active window IDs (tracked clients)
pub type AllowedWindows = std::sync::Arc<std::sync::RwLock<std::collections::HashSet<u32>>>;

/// How a backend tells whether a tracked client has focus, for "require EVE focus".
#[derive(Debug, Clone)]
pub enum FocusGate {
    /// Compare X11 input focus with the tracked windows and their descendants.
    TrackedWindows(AllowedWindows),
    /// The daemon follows focus itself and keeps this flag current (KWin previews, where
    /// clients have no X11 window ids).
    Flag(std::sync::Arc<std::sync::atomic::AtomicBool>),
}

/// Hotkey backend trait
///
/// Each backend must implement this trait to be used by the daemon
pub trait HotkeyBackend: Sized {
    /// Spawn the backend's listening threads
    ///
    /// # Arguments
    /// * `sender` - Channel to send detected hotkey commands to the main loop
    /// * `config` - Hotkey binding configuration
    /// * `device_id` - Optional specific input device to listen on (backend specific)
    /// * `require_eve_focus` - If true, backend should only trigger when EVE is focused (optimization)
    /// * `focus_gate` - How to tell whether a tracked client is focused
    ///
    /// Returns handles to spawned threads for cleanup on shutdown
    fn spawn(
        sender: Sender<TimestampedCommand>,
        config: HotkeyConfiguration,
        device_id: Option<String>,
        require_eve_focus: bool,
        focus_gate: FocusGate,
    ) -> Result<Vec<JoinHandle<()>>>;

    /// Check if this backend is available on the current system
    fn is_available() -> bool;

    /// Get human-readable backend name
    #[allow(dead_code)]
    fn name() -> &'static str;

    /// Get backend capabilities and limitations
    #[allow(dead_code)]
    fn capabilities() -> BackendCapabilities;
}
