use anyhow::{Context, Result};
use tracing::{debug, info, warn};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::*;

use super::super::dispatcher::EventContext;
use super::super::group_drag::{
    ChordButtons, GroupDragMember, GroupDragState, is_group_chord_press, shared_delta,
    translated_position,
};
use super::super::session_state::PreviewPress;
use super::super::snapping::{self, Rect};
use super::super::thumbnail::Thumbnail;
use crate::common::constants::mouse;
use crate::common::ipc::{DaemonMessage, ThumbnailSpatialUpdate};
use crate::common::types::{Position, SourceIdentity};
use crate::config::profile::PreviewClick;

/// Whether a press with exactly these modifiers held, lock keys aside, is the configured click.
fn is_preview_click(click: PreviewClick, button: u8, state: KeyButMask) -> bool {
    let (modifiers, expected_button) = match click {
        PreviewClick::CtrlLeft => (KeyButMask::CONTROL, mouse::BUTTON_LEFT),
        PreviewClick::AltLeft => (KeyButMask::MOD1, mouse::BUTTON_LEFT),
        PreviewClick::CtrlAltLeft => (KeyButMask::CONTROL | KeyButMask::MOD1, mouse::BUTTON_LEFT),
        PreviewClick::CtrlRight => (KeyButMask::CONTROL, mouse::BUTTON_RIGHT),
        PreviewClick::AltRight => (KeyButMask::MOD1, mouse::BUTTON_RIGHT),
        PreviewClick::CtrlAltRight => (KeyButMask::CONTROL | KeyButMask::MOD1, mouse::BUTTON_RIGHT),
    };
    let relevant = KeyButMask::CONTROL | KeyButMask::MOD1 | KeyButMask::SHIFT | KeyButMask::MOD4;
    button == expected_button && state & relevant == modifiers
}

fn source_window_for_pointer(
    ctx: &EventContext<'_, '_>,
    event_window: Window,
    event_root: Window,
    root_x: i16,
    root_y: i16,
    same_screen: bool,
) -> Option<Window> {
    if let Some((&source, thumbnail)) = ctx
        .eve_clients
        .iter()
        .find(|(_, thumbnail)| thumbnail.window() == event_window)
    {
        // A queued event for a preview that just hid must not target its replacement.
        return thumbnail.is_visible().then_some(source);
    }
    // Only root events can use coordinates; an unknown XID may be a destroyed preview.
    if event_window != ctx.app_ctx.screen.root
        || event_root != ctx.app_ctx.screen.root
        || !same_screen
    {
        return None;
    }
    ctx.eve_clients
        .iter()
        .find(|(_, thumbnail)| thumbnail.is_hovered(root_x, root_y) && thumbnail.is_visible())
        .map(|(&source, _)| source)
}

fn dragging_window(ctx: &EventContext<'_, '_>) -> Option<Window> {
    ctx.eve_clients
        .iter()
        .find(|(_, thumbnail)| thumbnail.input_state.dragging)
        .map(|(source_window, _)| *source_window)
}

fn start_group_drag(ctx: &mut EventContext<'_, '_>, anchor: Window, pointer_start: Position) {
    let moves_on_release = moves_on_release(ctx);
    let snap_threshold = ctx.daemon_config.profile.thumbnail_snap_threshold;
    let members = ctx
        .eve_clients
        .iter_mut()
        .filter_map(|(&source_window, thumbnail)| {
            // A drag that moves on release has not moved its preview yet.
            let start_position = if moves_on_release && has_moved(thumbnail, pointer_start) {
                dragged_position(thumbnail, pointer_start, snap_threshold)
            } else {
                thumbnail.current_position
            };
            // Nothing has been saved of the drag that this one takes over.
            let settled_position = if thumbnail.input_state.dragging {
                thumbnail.input_state.win_start
            } else {
                start_position
            };
            thumbnail.input_state.dragging = false;
            thumbnail.input_state.snap_targets.clear();
            thumbnail.is_visible().then_some(GroupDragMember {
                source_window,
                start_position,
                settled_position,
            })
        })
        .collect::<Vec<_>>();
    debug_assert!(members.iter().any(|member| member.source_window == anchor));

    debug!(
        anchor,
        member_count = members.len(),
        x = pointer_start.x,
        y = pointer_start.y,
        "Started group thumbnail drag"
    );

    *ctx.group_drag_state = GroupDragState::Active {
        anchor,
        pointer_start,
        members,
    };
}

fn commit_thumbnail_positions(ctx: &mut EventContext<'_, '_>, source_windows: &[Window]) {
    let mut updates = Vec::with_capacity(source_windows.len());
    for window in source_windows {
        let Some(thumbnail) = ctx.eve_clients.get(window) else {
            continue;
        };
        let (position, size) = (thumbnail.current_position, thumbnail.dimensions);
        if let Some(source) = thumbnail.saved_source_identity(&ctx.daemon_config.profile) {
            let saved = ctx.daemon_config.profile.thumbnail_settings(&source);
            if saved.is_none_or(|saved| saved.position() != position) {
                info!(
                    x = position.x,
                    y = position.y,
                    "Moved the preview of {}",
                    source.name
                );
            }
            ctx.daemon_config
                .profile
                .update_thumbnail_spatial(&source, position, size);
            updates.push(ThumbnailSpatialUpdate::new(source, position, size));
        }
    }

    if !updates.is_empty() {
        let update_count = updates.len();
        if let Err(error) = ctx
            .status_tx
            .send(DaemonMessage::PositionsChanged { updates })
        {
            warn!(error = %error, update_count, "Failed to send thumbnail position batch");
        } else {
            debug!(update_count, "Sent batched thumbnail position update");
        }
    }
}

/// Restores the layout from before the gesture when an external event interrupts a group drag.
/// `excluded_window` identifies a destroyed anchor that can no longer be repositioned.
pub(in crate::daemon) fn cancel_group_drag(
    ctx: &mut EventContext<'_, '_>,
    excluded_window: Option<Window>,
) -> Result<usize> {
    let Some(members) = ctx.group_drag_state.cancel_active() else {
        return Ok(0);
    };

    let mut queued_positions = Vec::with_capacity(members.len());
    let mut first_error = None;
    for member in members {
        if excluded_window == Some(member.source_window) {
            continue;
        }
        let Some(thumbnail) = ctx.eve_clients.get(&member.source_window) else {
            continue;
        };

        let restore_result = thumbnail
            .queue_reposition(member.settled_position.x, member.settled_position.y)
            .with_context(|| {
                format!(
                    "Failed to restore interrupted group drag for '{}'",
                    thumbnail.character_name
                )
            });
        match restore_result {
            Ok(()) => queued_positions.push((member.source_window, member.settled_position)),
            Err(error) if first_error.is_none() => first_error = Some(error),
            Err(_) => {}
        }
    }

    let mut flush_succeeded = true;
    if !queued_positions.is_empty()
        && let Err(error) = ctx
            .app_ctx
            .conn
            .flush()
            .context("Failed to flush restored group thumbnail positions")
    {
        flush_succeeded = false;
        if first_error.is_none() {
            first_error = Some(error);
        }
    }

    if flush_succeeded {
        for (source_window, position) in &queued_positions {
            if let Some(thumbnail) = ctx.eve_clients.get_mut(source_window) {
                thumbnail.confirm_reposition(*position);
            }
        }
    }
    if let Some(error) = first_error {
        return Err(error);
    }
    Ok(queued_positions.len())
}

/// End input before hiding a preview or changing the identity and geometry it represents.
pub(super) fn cancel_preview_input(ctx: &mut EventContext<'_, '_>, source: Window) {
    ctx.session_state.cancel_preview_press(source);
    let member = matches!(&*ctx.group_drag_state,
        GroupDragState::Active { members, .. } if members.iter().any(|m| m.source_window == source));
    if member && let Err(error) = cancel_group_drag(ctx, None) {
        warn!(error = %error, "Failed to restore hidden preview group drag");
    }
    if let Some(thumbnail) = ctx.eve_clients.get_mut(&source)
        && thumbnail.input_state.dragging
    {
        let start = thumbnail.input_state.win_start;
        thumbnail.input_state.dragging = false;
        thumbnail.input_state.snap_targets.clear();
        *ctx.group_drag_state = GroupDragState::SuppressingRelease(ChordButtons::Right);
        if let Err(error) = thumbnail.reposition(start.x, start.y) {
            warn!(source, error = %error, "Failed to restore hidden preview drag");
        }
    }
}

fn finish_group_drag(ctx: &mut EventContext<'_, '_>, released_button: u8) {
    let Some(members) = ctx.group_drag_state.finish_active(released_button) else {
        return;
    };

    let moved_windows = members
        .iter()
        .filter_map(|member| {
            ctx.eve_clients
                .get(&member.source_window)
                .filter(|thumbnail| thumbnail.current_position != member.settled_position)
                .map(|_| member.source_window)
        })
        .collect::<Vec<_>>();

    commit_thumbnail_positions(ctx, &moved_windows);

    debug!(
        moved_count = moved_windows.len(),
        released_button, "Finished group thumbnail drag"
    );
}

fn remembered_eve_identity(ctx: &EventContext<'_, '_>, window: Window) -> Option<SourceIdentity> {
    ctx.sources
        .remembered_character(window)
        .map(SourceIdentity::eve)
}

/// Capture a preview click or start a single/group drag.
#[tracing::instrument(level = "debug", skip(ctx), fields(window = event.event))]
pub fn handle_button_press(ctx: &mut EventContext, event: ButtonPressEvent) -> Result<()> {
    debug!(
        x = event.root_x,
        y = event.root_y,
        detail = event.detail,
        "ButtonPress received"
    );

    if matches!(event.detail, mouse::BUTTON_LEFT | mouse::BUTTON_RIGHT) {
        ctx.session_state.preview_press = None;
    }
    if ctx
        .group_drag_state
        .should_suppress_press(event.detail, event.state)
    {
        return Ok(());
    }

    let pointer_window = source_window_for_pointer(
        ctx,
        event.event,
        event.root,
        event.root_x,
        event.root_y,
        event.same_screen,
    );

    if is_group_chord_press(event.detail, event.state) {
        // If RMB started a normal drag, promote that exact preview even when X11 reports
        // the second button over a different window under the active pointer grab.
        let visible_drag_owner = dragging_window(ctx).filter(|source_window| {
            ctx.eve_clients
                .get(source_window)
                .is_some_and(Thumbnail::is_visible)
        });
        let Some(anchor) = visible_drag_owner.or(pointer_window) else {
            return Ok(());
        };
        start_group_drag(ctx, anchor, Position::new(event.root_x, event.root_y));
        return Ok(());
    }

    let Some(clicked_window) = pointer_window else {
        return Ok(()); // No thumbnail was clicked
    };

    let toggles_skip = ctx
        .daemon_config
        .profile
        .click_toggle_skip
        .is_some_and(|click| is_preview_click(click, event.detail, event.state));
    if toggles_skip || event.detail == mouse::BUTTON_LEFT {
        let on_preview = event.same_screen
            && ctx.eve_clients[&clicked_window].is_hovered(event.root_x, event.root_y);
        ctx.session_state.preview_press = on_preview.then_some(PreviewPress {
            source: clicked_window,
            button: event.detail,
            toggles_skip,
        });
    }
    if toggles_skip || event.detail != mouse::BUTTON_RIGHT {
        return Ok(());
    }

    // Collect snap targets before mutably borrowing the dragged thumbnail.
    let snap_targets = ctx
        .eve_clients
        .iter()
        .filter(|(win, t)| **win != clicked_window && t.is_visible())
        .filter_map(|(_, t)| {
            ctx.app_ctx
                .conn
                .get_geometry(t.window())
                .ok()
                .and_then(|req| req.reply().ok())
                .map(|geom| Rect {
                    x: geom.x,
                    y: geom.y,
                    width: t.dimensions.width,
                    height: t.dimensions.height,
                })
        })
        .collect();

    // Now get mutable reference to the clicked thumbnail
    if let Some(thumbnail) = ctx.eve_clients.get_mut(&clicked_window) {
        debug!(window = thumbnail.window(), source = %thumbnail.character_name, "ButtonPress on thumbnail");
        let geom = ctx
            .app_ctx
            .conn
            .get_geometry(thumbnail.window())
            .context("Failed to send geometry query on button press")?
            .reply()
            .context(format!(
                "Failed to get geometry on button press for '{}'",
                thumbnail.character_name
            ))?;
        thumbnail.input_state.drag_start = Position::new(event.root_x, event.root_y);
        thumbnail.input_state.win_start = Position::new(geom.x, geom.y);

        thumbnail.input_state.snap_targets = snap_targets;
        thumbnail.input_state.dragging = true;
        debug!(
            window = thumbnail.window(),
            snap_target_count = thumbnail.input_state.snap_targets.len(),
            "Started dragging thumbnail with cached snap targets"
        );
    }

    Ok(())
}

/// Handle button releases, completing group drags before normal click/drag behavior.
pub fn handle_button_release(ctx: &mut EventContext, event: ButtonReleaseEvent) -> Result<()> {
    debug!(
        x = event.root_x,
        y = event.root_y,
        detail = event.detail,
        "ButtonRelease received"
    );

    let press = ctx
        .session_state
        .preview_press
        .take_if(|press| press.button == event.detail);
    if ctx
        .group_drag_state
        .consume_suppressed_release(event.detail)
    {
        debug!(detail = event.detail, "Suppressed chord release");
        return Ok(());
    }

    if ctx.group_drag_state.is_active()
        && matches!(event.detail, mouse::BUTTON_LEFT | mouse::BUTTON_RIGHT)
    {
        if moves_on_release(ctx) {
            move_dragged_previews(ctx, Position::new(event.root_x, event.root_y))?;
        }
        finish_group_drag(ctx, event.detail);
        return Ok(());
    }

    // A click counts only if the button is released over the preview it was pressed on.
    let click = press.filter(|press| {
        event.same_screen
            && ctx.eve_clients.get(&press.source).is_some_and(|thumbnail| {
                thumbnail.is_visible() && thumbnail.is_hovered(event.root_x, event.root_y)
            })
    });
    if press.is_some_and(|press| press.toggles_skip) {
        if let Some(click) = click {
            super::state::toggle_skip(ctx, click.source);
        }
        return Ok(());
    }

    let pointer_window = source_window_for_pointer(
        ctx,
        event.event,
        event.root,
        event.root_x,
        event.root_y,
        event.same_screen,
    );
    let clicked_key = if event.detail == mouse::BUTTON_RIGHT {
        // Complete the preview that owns the active RMB drag, even if the pointer was
        // released outside it or over another preview.
        dragging_window(ctx).or(pointer_window)
    } else if event.detail == mouse::BUTTON_LEFT {
        click.map(|click| click.source)
    } else {
        pointer_window
    };

    let Some(clicked_key) = clicked_key else {
        debug!("No thumbnail hovered at release position");
        return Ok(());
    };

    let pointer = Position::new(event.root_x, event.root_y);
    if event.detail == mouse::BUTTON_RIGHT
        && moves_on_release(ctx)
        && has_moved(&ctx.eve_clients[&clicked_key], pointer)
    {
        move_dragged_previews(ctx, pointer)?;
    }

    let mut clicked_src: Option<Window> = None;
    let mut clicked_identity = None;
    let mut finished_single_drag = false;
    let is_left_click = event.detail == mouse::BUTTON_LEFT;

    if let Some(thumbnail) = ctx.eve_clients.get_mut(&clicked_key) {
        debug!(window = thumbnail.window(), source = %thumbnail.character_name, "ButtonRelease on thumbnail");
        let src = thumbnail.src();
        clicked_src = Some(src);

        // Collect data we need for border updates before the mutable borrow
        clicked_identity = thumbnail.effective_source_identity();

        if event.detail == mouse::BUTTON_RIGHT {
            finished_single_drag = thumbnail.input_state.dragging;
            thumbnail.input_state.dragging = false;
            thumbnail.input_state.snap_targets.clear();
        }
    }

    if finished_single_drag {
        commit_thumbnail_positions(ctx, &[clicked_key]);
    }

    if is_left_click && let Some(target) = clicked_src {
        if clicked_identity.is_none() {
            clicked_identity = remembered_eve_identity(ctx, clicked_key);
        }
        super::super::activation::begin(
            ctx,
            target,
            clicked_identity.as_ref(),
            event.time,
            super::super::activation::ActivationOrigin::Click,
        );
    }

    Ok(())
}

/// Whether a drag moves its previews only when the button is released.
///
/// On xwayland-satellite the pointer's place on the screen is worked out from where the preview
/// is now and where the pointer would be on a preview that had not moved. Each move would count
/// twice, and the preview would run away from the pointer.
fn moves_on_release(ctx: &EventContext<'_, '_>) -> bool {
    ctx.session_state.preview_parent.is_some()
}

/// Whether the pointer has left the place where the drag of `thumbnail` started. Without that
/// it is a click, which must not snap the preview to another one.
fn has_moved(thumbnail: &Thumbnail, pointer: Position) -> bool {
    thumbnail.input_state.dragging && thumbnail.input_state.drag_start != pointer
}

/// Follow the pointer with the dragged previews.
#[tracing::instrument(level = "debug", skip(ctx), fields(window = event.event))]
pub fn handle_motion_notify(ctx: &mut EventContext, event: MotionNotifyEvent) -> Result<()> {
    tracing::trace!(x = event.root_x, y = event.root_y, "MotionNotify received");

    if moves_on_release(ctx) {
        return Ok(());
    }
    move_dragged_previews(ctx, Position::new(event.root_x, event.root_y))
}

/// Move a captured group without snapping, or process a single drag with snapping.
fn move_dragged_previews(ctx: &mut EventContext<'_, '_>, pointer_now: Position) -> Result<()> {
    let group_state = &*ctx.group_drag_state;
    let eve_clients = &mut *ctx.eve_clients;
    if let GroupDragState::Active {
        pointer_start,
        members,
        ..
    } = group_state
    {
        let pointer_start = *pointer_start;
        let delta = shared_delta(members, pointer_start, pointer_now);

        for member in members {
            let Some(thumbnail) = eve_clients.get(&member.source_window) else {
                continue;
            };
            let position = translated_position(member.start_position, delta);
            thumbnail
                .queue_reposition(position.x, position.y)
                .with_context(|| {
                    format!(
                        "Failed to queue group drag move for '{}'",
                        thumbnail.character_name
                    )
                })?;
        }

        ctx.app_ctx
            .conn
            .flush()
            .context("Failed to flush group thumbnail drag moves")?;
        for member in members {
            if let Some(thumbnail) = eve_clients.get_mut(&member.source_window) {
                let position = translated_position(member.start_position, delta);
                thumbnail.confirm_reposition(position);
            }
        }
        return Ok(());
    }

    // Find the dragging thumbnail
    let Some(dragging_window) = dragging_window(ctx) else {
        return Ok(());
    };

    let snap_threshold = ctx.daemon_config.profile.thumbnail_snap_threshold;

    let thumbnail = ctx
        .eve_clients
        .get_mut(&dragging_window)
        .context("Dragging window not found in clients map")?;
    let position = dragged_position(thumbnail, pointer_now, snap_threshold);

    tracing::trace!(
        window = thumbnail.window(),
        from_x = thumbnail.input_state.win_start.x,
        from_y = thumbnail.input_state.win_start.y,
        to_x = position.x,
        to_y = position.y,
        "Dragging thumbnail to new position"
    );

    // Always reposition (let X11 handle no-op if position unchanged)
    thumbnail
        .reposition(position.x, position.y)
        .with_context(|| {
            format!(
                "Failed to handle drag motion for '{}'",
                thumbnail.character_name
            )
        })
}

/// Where a single drag puts its preview for a pointer position, with snapping.
fn dragged_position(thumbnail: &Thumbnail, pointer: Position, snap_threshold: u16) -> Position {
    let drag = &thumbnail.input_state;
    let x = drag.win_start.x + (pointer.x - drag.drag_start.x);
    let y = drag.win_start.y + (pointer.y - drag.drag_start.y);
    let dragged_rect = Rect {
        x,
        y,
        width: thumbnail.dimensions.width,
        height: thumbnail.dimensions.height,
    };
    snapping::find_snap_position(dragged_rect, &drag.snap_targets, snap_threshold)
        .unwrap_or_else(|| Position::new(x, y))
}
