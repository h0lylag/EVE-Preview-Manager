//! Session-only focus and preview visibility state, such as delayed hiding when tracked sources
//! lose focus.

use x11rb::protocol::xproto::Window;

/// A button held down on a preview, which acts when it is released over the same preview.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PreviewPress {
    pub source: Window,
    pub button: u8,
    /// Releasing it toggles Skip instead of switching to the source.
    pub toggles_skip: bool,
}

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

    /// Which client the previews belong to, where the window manager needs them to have one.
    pub(super) preview_parent: Option<super::preview_parent::PreviewParent>,

    /// The pending click. A right-button press that starts a drag is not one.
    pub(super) preview_press: Option<PreviewPress>,
}

impl SessionState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Forget a pending click on the preview of `source`.
    pub(super) fn cancel_preview_press(&mut self, source: Window) {
        self.preview_press.take_if(|press| press.source == source);
    }

    /// Remove a destroyed or stale source from session tracking.
    pub fn remove_window(&mut self, window: Window) {
        if let Some(parent) = &mut self.preview_parent {
            parent.source_removed(window, std::time::Instant::now());
        }
        self.preview_visibility.source_removed(window);
        self.cancel_preview_press(window);
    }
}
