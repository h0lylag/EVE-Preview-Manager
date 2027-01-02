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

use super::{dispatcher::EventContext, handlers::state::reconcile_previews};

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
const RESIZE_SETTLE: Duration = Duration::from_millis(120);

#[derive(Debug, Default, Clone, Copy)]
enum Phase {
    #[default]
    Idle,
    WaitingToDetach(Instant),
    // Block visibility before the first X request. Start the timer after the last reply.
    Unmapping,
    Detached {
        map_at: Instant,
        focus_changed: bool,
    },
}

#[derive(Debug, Default)]
pub(super) struct PreviewParent {
    focused: Option<Window>,
    hovered: Option<Window>,
    attached: Option<Window>,
    phase: Phase,
    // Resize notifications are independent of focus changes.
    restore_at: Option<Instant>,
}

impl PreviewParent {
    pub(super) fn focus(&mut self, source: Window, now: Instant) {
        if self.focused == Some(source) {
            return;
        }
        self.focused = Some(source);
        if let Phase::Detached { focus_changed, .. } = &mut self.phase {
            *focus_changed = true;
            return;
        }
        self.phase = if self.attached == Some(source) {
            Phase::Idle
        } else if self.hovered == Some(source) {
            Phase::WaitingToDetach(now)
        } else {
            Phase::WaitingToDetach(now + POINTER_GRACE)
        };
    }

    pub(super) fn pointer_entered(&mut self, source: Window, now: Instant) {
        self.hovered = Some(source);
        if !self.is_detached() && self.focused == Some(source) && self.attached != Some(source) {
            self.phase = Phase::WaitingToDetach(now);
        }
    }

    pub(super) fn source_removed(&mut self, source: Window, now: Instant) {
        self.hovered.take_if(|id| *id == source);
        let lost_parent = self.attached.take_if(|id| *id == source).is_some();
        if self.focused.take_if(|id| *id == source).is_some() {
            self.restore_at = None;
            if !self.is_detached() {
                self.phase = Phase::Idle;
            }
        } else if lost_parent && self.focused.is_some() {
            self.phase = Phase::WaitingToDetach(now);
        }
    }

    pub(super) fn is_detached(&self) -> bool {
        matches!(self.phase, Phase::Unmapping | Phase::Detached { .. })
    }

    pub(super) fn configured(&mut self, window: Window, now: Instant) {
        if self.focused == Some(window) {
            self.restore_at = Some(now + RESIZE_SETTLE);
        }
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        match self.phase {
            Phase::Idle => self.restore_at,
            Phase::WaitingToDetach(at) => Some(self.restore_at.map_or(at, |t| t.min(at))),
            Phase::Unmapping => None,
            Phase::Detached { map_at, .. } => Some(map_at),
        }
    }

    fn is_due(&self, now: Instant) -> bool {
        matches!(self.phase, Phase::WaitingToDetach(at) if now >= at)
    }

    fn postpone(&mut self, now: Instant) {
        if self.is_due(now) {
            self.phase = Phase::WaitingToDetach(now + DRAG_RECHECK);
        }
        if self.restore_at.is_some_and(|at| now >= at) {
            self.restore_at = Some(now + DRAG_RECHECK);
        }
    }

    fn detached(&mut self, now: Instant) {
        self.attached = None;
        self.phase = Phase::Detached {
            map_at: now + UNMAPPED,
            focus_changed: false,
        };
    }

    fn reattached(&mut self, now: Instant) {
        let Phase::Detached { focus_changed, .. } = self.phase else {
            return;
        };
        self.restore_at = None;
        self.attached = self.hovered.or(self.focused);
        self.phase = if focus_changed && self.focused.is_some() && self.attached != self.focused {
            Phase::WaitingToDetach(now + POINTER_GRACE)
        } else {
            Phase::Idle
        };
    }
}

/// Move the visible previews to the focused client when they have to follow the focus.
pub(super) fn follow_focus(ctx: &mut EventContext<'_, '_>, now: Instant) {
    let Some(parent) = &mut ctx.session_state.preview_parent else {
        return;
    };
    if parent.deadline().is_none_or(|at| now < at) {
        return;
    }
    if parent.is_detached() {
        parent.reattached(now);
        debug!(?parent, "Mapping the previews again to follow the focus");
        restore_positions(ctx);
        reconcile_previews(ctx);
        return;
    }
    // Unmapping loses the grab. Repositioning during a satellite drag also
    // changes the root coordinates that will be reported on release.
    if ctx.group_drag_state.is_active()
        || ctx
            .eve_clients
            .values()
            .any(|thumbnail| thumbnail.input_state.dragging)
    {
        parent.postpone(now);
        return;
    }
    if !parent.is_due(now) {
        parent.restore_at = None;
        restore_positions(ctx);
        return;
    }
    // Block every path that can show a preview, including newly discovered clients.
    parent.phase = Phase::Unmapping;
    reconcile_previews(ctx);
    // Every unmap waits for X. Give the last window the entire interval too.
    if let Some(parent) = &mut ctx.session_state.preview_parent {
        parent.detached(now.max(Instant::now()));
    }
}

/// Satellite can slide several popups to the same edge of a narrow tile.
/// The requested layout stays authoritative even when X reports a constrained position.
fn restore_positions(ctx: &EventContext<'_, '_>) {
    for thumbnail in ctx.eve_clients.values() {
        let position = thumbnail.current_position;
        if let Err(error) = thumbnail.queue_reposition(position.x, position.y) {
            warn!(character = %thumbnail.character_name, %error, "Failed to restore preview position");
        }
    }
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
        assert_eq!(parent.deadline(), None, "wait for the pointer to enter B");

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

    #[test]
    fn closing_the_old_parent_reattaches_to_the_surviving_client() {
        let now = Instant::now();
        let mut parent = attached_to_a(now);
        parent.focus(B, now);
        parent.source_removed(A, now);
        assert!(parent.is_due(now));
        parent.detached(now);
        parent.reattached(now + UNMAPPED);
        assert_eq!(parent.attached, Some(B));
    }

    #[test]
    fn closing_a_client_during_unmap_preserves_the_deadline() {
        let now = Instant::now();
        let mut parent = attached_to_a(now);
        parent.detached(now);
        parent.source_removed(A, now);
        assert_eq!(parent.focused, None);
        assert_eq!(parent.hovered, None);
        parent.focus(B, now);
        assert_eq!(parent.deadline(), Some(now + UNMAPPED));
        parent.reattached(now + UNMAPPED);
        assert_eq!(parent.attached, Some(B));
        assert_eq!(parent.deadline(), None);
    }
}
