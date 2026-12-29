//! Session-only focus and preview visibility state, such as delayed hiding when tracked sources
//! lose focus.

use x11rb::protocol::xproto::Window;

/// Runtime window and focus state, never persisted to disk.
#[derive(Default)]
pub struct SessionState {
    pub(super) focus: super::activation::FocusRuntime,
    /// Focus-loss hiding remains active until source focus is confirmed, even with no previews.
    pub focus_hidden: bool,

    /// Deadline for hiding thumbnails after focus loss (hysteresis).
    pub focus_loss_deadline: Option<std::time::Instant>,

    /// Preview hiding state, including sources awaiting a successful focus observation.
    pub(super) preview_visibility: super::preview_visibility::PreviewVisibility,

    /// Source whose preview received the pending left-button press.
    pub(super) pressed_preview_source: Option<Window>,
}

impl SessionState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Remove a destroyed or stale source from session tracking.
    pub fn remove_window(&mut self, window: Window) {
        self.preview_visibility.source_removed(window);
        if self.pressed_preview_source == Some(window) {
            self.pressed_preview_source = None;
        }
    }
}
