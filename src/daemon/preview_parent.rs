//! Keeps the previews with the focused client on xwayland-satellite, as used by niri.
//!
//! Wayland has no windows that stand on their own like X11's override-redirect ones, so
//! xwayland-satellite makes each preview a popup of another window and picks that window only
//! when the preview is mapped: the one last under the pointer, or else the one last focused. A
//! popup is out of sight together with its window, so without mapping the previews again they
//! would all disappear on the first switch.

use std::time::{Duration, Instant};

use tracing::{debug, warn};
use x11rb::protocol::xproto::Window;

use super::dispatcher::EventContext;

/// The name xwayland-satellite gives itself as the window manager.
pub(super) const WINDOW_MANAGER: &str = "xwayland-satellite";

/// How long the pointer may take to reach a newly focused client, which niri scrolls into view.
/// The pointer may also never get there, such as on another monitor.
const POINTER_GRACE: Duration = Duration::from_millis(600);
/// How long the previews stay unmapped. A window that is mapped again before xwayland-satellite
/// has let go of its old surface is never shown.
const UNMAPPED: Duration = Duration::from_millis(50);
/// How long to wait before looking again whether a drag has ended.
const DRAG_RECHECK: Duration = Duration::from_millis(100);

#[derive(Debug, Default)]
pub(super) struct PreviewParent {
    focused: Option<Window>,
    /// The source the pointer entered last.
    hovered: Option<Window>,
    /// The source the previews are believed to belong to. None while they are unmapped.
    attached: Option<Window>,
    /// When to unmap the previews.
    due: Option<Instant>,
    /// When to map them again. Nothing else is due until then.
    map_at: Option<Instant>,
}

impl PreviewParent {
    pub(super) fn focus(&mut self, source: Window, now: Instant) {
        if self.focused == Some(source) {
            return;
        }
        self.focused = Some(source);
        self.due = (self.attached != Some(source)).then(|| {
            if self.hovered == Some(source) {
                now
            } else {
                now + POINTER_GRACE
            }
        });
    }

    pub(super) fn pointer_entered(&mut self, source: Window, now: Instant) {
        self.hovered = Some(source);
        // Passing over an unfocused client next to the focused one leaves the previews alone.
        if self.focused == Some(source) && self.attached != Some(source) {
            self.due = Some(now);
        }
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.map_at.or(self.due)
    }

    fn is_due(&self, now: Instant) -> bool {
        self.map_at.is_none() && self.due.is_some_and(|due| now >= due)
    }

    fn postpone(&mut self, now: Instant) {
        self.due = Some(now + DRAG_RECHECK);
    }

    fn detached(&mut self, now: Instant) {
        self.due = None;
        self.attached = None;
        self.map_at = Some(now + UNMAPPED);
    }

    fn reattached(&mut self, now: Instant) {
        self.map_at = None;
        self.attached = self.hovered.or(self.focused);
        // The focus may have moved on meanwhile, to a client the pointer has yet to reach.
        self.due = self
            .due
            .filter(|_| self.attached != self.focused)
            .map(|_| now + POINTER_GRACE);
    }
}

/// Move the visible previews to the focused client when they have to follow the focus.
pub(super) fn follow_focus(ctx: &mut EventContext<'_, '_>, now: Instant) {
    let Some(parent) = &mut ctx.session_state.preview_parent else {
        return;
    };
    if parent.map_at.is_some_and(|map_at| now >= map_at) {
        parent.reattached(now);
        debug!(?parent, "Mapping the previews again to follow the focus");
        // Popups stack in the order they are mapped; keep to the one the previews were made in.
        let mut previews: Vec<_> = ctx.eve_clients.values().collect();
        previews.sort_unstable_by_key(|thumbnail| thumbnail.window());
        for thumbnail in previews {
            if let Err(error) = thumbnail.attach() {
                warn!(character = %thumbnail.character_name, %error, "Failed to map a preview again");
            }
        }
    }
    if !parent.is_due(now) {
        return;
    }
    // Unmapping the preview under the pointer would end the drag.
    if ctx.group_drag_state.is_active()
        || ctx
            .eve_clients
            .values()
            .any(|thumbnail| thumbnail.input_state.dragging)
    {
        parent.postpone(now);
        return;
    }
    for thumbnail in ctx.eve_clients.values() {
        if let Err(error) = thumbnail.detach() {
            warn!(character = %thumbnail.character_name, %error, "Failed to unmap a preview");
        }
    }
    // Each unmap waits for the X server, and the last preview needs the whole gap as well.
    parent.detached(now.max(Instant::now()));
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: Window = 10;
    const B: Window = 20;

    fn attached_to_a(now: Instant) -> PreviewParent {
        let mut parent = PreviewParent::default();
        parent.pointer_entered(A, now);
        parent.focus(A, now);
        assert!(parent.is_due(now));
        parent.detached(now);
        parent.reattached(now);
        assert_eq!(parent.attached, Some(A));
        parent
    }

    #[test]
    fn previews_follow_once_the_pointer_reaches_the_focused_client() {
        let now = Instant::now();
        let mut parent = attached_to_a(now);

        parent.focus(B, now);
        assert!(!parent.is_due(now), "B is still scrolling into view");
        parent.pointer_entered(B, now);
        assert!(parent.is_due(now));
        parent.detached(now);
        parent.reattached(now);
        assert_eq!(parent.deadline(), None);

        parent.focus(B, now);
        parent.pointer_entered(B, now);
        assert_eq!(parent.deadline(), None, "nothing changed");
    }

    #[test]
    fn previews_follow_later_when_the_pointer_stays_elsewhere() {
        let now = Instant::now();
        let mut parent = attached_to_a(now);

        parent.focus(B, now);
        assert!(parent.is_due(now + POINTER_GRACE));
        parent.detached(now);
        parent.reattached(now);
        assert_eq!(parent.attached, Some(A), "the pointer decides");

        parent.pointer_entered(B, now);
        assert!(parent.is_due(now));
    }

    #[test]
    fn previews_stay_when_the_pointer_crosses_an_unfocused_client() {
        let now = Instant::now();
        let mut parent = attached_to_a(now);

        parent.pointer_entered(B, now);
        assert_eq!(parent.deadline(), None);
        parent.focus(B, now);
        assert!(parent.is_due(now));
    }

    #[test]
    fn a_quick_switch_back_needs_nothing() {
        let now = Instant::now();
        let mut parent = attached_to_a(now);

        parent.focus(B, now);
        parent.focus(A, now);
        assert_eq!(parent.deadline(), None);
    }

    #[test]
    fn a_pointer_that_arrives_while_the_previews_are_unmapped_does_not_unmap_them_again() {
        let now = Instant::now();
        let mut parent = attached_to_a(now);

        parent.focus(B, now);
        let due = now + POINTER_GRACE;
        parent.detached(due);
        parent.pointer_entered(B, due + UNMAPPED / 2);
        assert_eq!(parent.deadline(), Some(due + UNMAPPED));
        assert!(!parent.is_due(due + UNMAPPED));
        parent.reattached(due + UNMAPPED);
        assert_eq!(parent.attached, Some(B));
        assert_eq!(parent.deadline(), None);
    }

    #[test]
    fn a_switch_back_while_the_previews_are_unmapped_moves_them_back() {
        let now = Instant::now();
        let mut parent = attached_to_a(now);

        parent.pointer_entered(B, now);
        parent.focus(B, now);
        parent.detached(now);
        parent.focus(A, now);
        assert_eq!(parent.deadline(), Some(now + UNMAPPED));
        let mapped = now + UNMAPPED;
        parent.reattached(mapped);
        assert_eq!(parent.attached, Some(B), "the pointer is still there");
        assert_eq!(parent.deadline(), Some(mapped + POINTER_GRACE));
        parent.pointer_entered(A, mapped);
        assert!(parent.is_due(mapped));
    }
}
