//! X11 event processing for the daemon process
//!
//! Dispatcher that routes X11 events to specialized handlers.

use anyhow::Result;
use std::collections::HashMap;
use x11rb::protocol::Event::{self, CreateNotify, DamageNotify, DestroyNotify, PropertyNotify};
use x11rb::protocol::xproto::*;

use super::cycle_state::CycleState;
use super::group_drag::GroupDragState;
use super::session_state::SessionState;
use super::source_registry::SourceRegistry;
use super::thumbnail::Thumbnail;
use crate::config::DaemonConfig;

use crate::common::ipc::DaemonMessage;
use crate::x11::AppContext;
use ipc_channel::ipc::IpcSender;

use super::handlers;

/// Context bundle for event handlers to reduce argument count
pub(super) struct EventContext<'a, 'b> {
    pub app_ctx: &'b AppContext<'a>,
    pub daemon_config: &'b mut DaemonConfig,
    pub eve_clients: &'b mut HashMap<Window, Thumbnail<'a>>,
    pub session_state: &'b mut SessionState,
    pub cycle_state: &'b mut CycleState,
    pub sources: &'b mut SourceRegistry,
    pub group_drag_state: &'b mut GroupDragState,
    pub status_tx: &'b IpcSender<DaemonMessage>,
    pub font_renderer: &'b crate::daemon::font::FontRenderer,
    pub display_config: &'b crate::config::DisplayConfig,
}

pub(super) fn handle_event(ctx: &mut EventContext, event: Event) -> Result<()> {
    match event {
        DamageNotify(event) => handlers::window::handle_damage_notify(ctx, event),
        Event::Expose(event) => handlers::window::handle_expose(ctx, event),
        CreateNotify(event) => handlers::window::handle_create_notify(ctx, event),
        Event::MapNotify(event) => handlers::window::handle_map_notify(ctx, event),
        // Sent when the window becomes viewable, also when that takes mapping a window around it.
        Event::VisibilityNotify(event) => {
            handlers::window::show_if_restored(ctx, event.window);
            Ok(())
        }
        Event::UnmapNotify(event) => {
            if super::activation::structure_change_affects_focus(ctx, event.window) {
                super::activation::reconcile(ctx, std::time::Instant::now());
            }
            Ok(())
        }
        DestroyNotify(event) => handlers::window::handle_destroy_notify(ctx, event),
        Event::FocusIn(event) => handlers::state::handle_focus_in(ctx, event),
        Event::FocusOut(event) => handlers::state::handle_focus_out(ctx, event),
        Event::ConfigureNotify(event) => {
            if let Some(parent) = &mut ctx.session_state.preview_parent {
                parent.configured(event.window, std::time::Instant::now());
            }
            Ok(())
        }
        Event::EnterNotify(event) => {
            if event.mode == NotifyMode::NORMAL
                && ctx.sources.contains(event.event)
                && let Some(parent) = &mut ctx.session_state.preview_parent
            {
                parent.pointer_entered(event.event, std::time::Instant::now());
            }
            Ok(())
        }
        Event::ButtonPress(event) => handlers::input::handle_button_press(ctx, event),
        Event::ButtonRelease(event) => handlers::input::handle_button_release(ctx, event),
        Event::MotionNotify(event) => handlers::input::handle_motion_notify(ctx, event),
        PropertyNotify(event) => {
            if event.atom == ctx.app_ctx.atoms.wm_name || event.atom == ctx.app_ctx.atoms.wm_class {
                handlers::window::handle_identity_update(ctx, event.window)
            } else if event.atom == ctx.app_ctx.atoms.net_wm_name
                || event.atom == ctx.app_ctx.atoms.net_wm_visible_name
            {
                handlers::window::handle_modern_title_update(ctx, event.window)
            } else if event.atom == ctx.app_ctx.atoms.net_wm_state
                || event.atom == ctx.app_ctx.atoms.wm_state
            {
                handlers::state::handle_window_state(ctx, event.window, event.atom)
            } else {
                Ok(())
            }
        }
        Event::XfixesSelectionNotify(event)
            if event.selection == ctx.app_ctx.compositor.selection() =>
        {
            handlers::window::handle_compositor_selection(ctx, event)
        }
        Event::ReparentNotify(event) => {
            if let Some(thumbnail) = ctx.eve_clients.get_mut(&event.window) {
                thumbnail.set_parent(
                    super::focus::real_window(ctx.app_ctx, event.parent).then_some(event.parent),
                );
                // Framing, unframing and frame swaps change the window the preview reads through.
                if let Err(error) = thumbnail.rebind_source(ctx.app_ctx) {
                    tracing::warn!(
                        window = event.window,
                        error = ?error,
                        "Failed to rebind preview after reparent"
                    );
                }
            }
            super::activation::reconcile(ctx, std::time::Instant::now());
            Ok(())
        }
        _ => Ok(()),
    }
}
