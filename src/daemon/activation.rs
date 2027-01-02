//! Session-only activation transactions and observed-focus visibility policy.

use std::time::{Duration, Instant};

use tracing::{debug, info, warn};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, Window};

use super::border_update::{BorderFocus, sync_focused_borders};
use super::dispatcher::EventContext;
use super::focus::{self, FocusObservation, FocusOwner};
use super::handlers;
use super::preview_parent::{self, PreviewParent};
use super::session_state::SessionState;
use crate::common::constants::MANAGER_WINDOW_CLASS;
use crate::common::types::SourceIdentity;
use crate::x11::{activate_window, minimize_window, refresh_pointer_state, unminimize_window};

const PROBE_INTERVAL: Duration = Duration::from_millis(50);
const ACTIVATION_TIMEOUT: Duration = Duration::from_millis(1000);
const HIDE_DELAY: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ActivationOrigin {
    Hotkey,
    Click,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActivationOutcome {
    Confirmed,
    TargetClosed,
    TimedOut,
    /// The focus went to a window that is neither the target nor the one the user came from.
    WentElsewhere,
}

#[derive(Debug)]
struct PendingActivation {
    generation: u64,
    target: Window,
    /// For the log, which may have to name a target that is gone.
    name: String,
    origin: Option<FocusObservation>,
    requested_at: Instant,
    deadline: Instant,
    minimize: bool,
    kind: ActivationOrigin,
}

#[derive(Default)]
pub(super) struct FocusRuntime {
    generation: u64,
    pending: Option<PendingActivation>,
    last_observation: Option<FocusObservation>,
    next_probe: Option<Instant>,
    // This belongs to the continuous focus transition, not to a request generation.
    unresolved_since: Option<Instant>,
    observation_failed: bool,
}

impl Drop for FocusRuntime {
    fn drop(&mut self) {
        if let Some(pending) = &self.pending {
            debug!(
                generation = pending.generation,
                target = pending.target,
                "Activation cancelled: session ended"
            );
        }
    }
}

impl FocusRuntime {
    fn request(
        &mut self,
        target: Window,
        name: String,
        origin: Option<FocusObservation>,
        minimize: bool,
        kind: ActivationOrigin,
        now: Instant,
    ) {
        self.generation = self.generation.wrapping_add(1);
        if let Some(previous) = self.pending.take() {
            debug!(
                generation = previous.generation,
                target = previous.target,
                "Activation superseded"
            );
        }
        self.pending = Some(PendingActivation {
            generation: self.generation,
            target,
            name,
            origin,
            requested_at: now,
            deadline: now + ACTIVATION_TIMEOUT,
            minimize,
            kind,
        });
        self.next_probe = Some(now);
    }

    fn outcome(
        &self,
        observation: Option<FocusObservation>,
        target_exists: bool,
        now: Instant,
    ) -> Option<ActivationOutcome> {
        let pending = self.pending.as_ref()?;
        if !target_exists {
            return Some(ActivationOutcome::TargetClosed);
        }
        if now >= pending.deadline {
            return Some(ActivationOutcome::TimedOut);
        }
        let observation = observation?;
        if observation.explicit_source() == Some(pending.target) {
            return Some(ActivationOutcome::Confirmed);
        }
        if !observation.pointer_root
            && matches!(observation.owner, FocusOwner::Outside(_))
            && pending
                .origin
                .is_some_and(|origin| origin.pointer_root || origin.owner != observation.owner)
        {
            return Some(ActivationOutcome::WentElsewhere);
        }
        None
    }
}

/// Effective hide time preserves the original hysteresis across requests and grace expiry.
fn hide_deadline(session: &SessionState) -> Option<Instant> {
    if session.focus.observation_failed {
        return None;
    }
    let original = session.focus_loss_deadline?;
    match (&session.focus.pending, session.focus.unresolved_since) {
        (Some(pending), Some(since)) => {
            Some(original.max(pending.deadline.min(since + ACTIVATION_TIMEOUT)))
        }
        _ => Some(original),
    }
}

pub(super) fn next_deadline(session: &SessionState) -> Option<Instant> {
    [
        session.focus.next_probe,
        session
            .focus
            .pending
            .as_ref()
            .map(|pending| pending.deadline),
        hide_deadline(session),
        session
            .preview_parent
            .as_ref()
            .and_then(PreviewParent::deadline),
    ]
    .into_iter()
    .flatten()
    .min()
}

/// The client a shortcut for the current client acts on, given the one that has the focus.
///
/// While the client that the user is leaving still has the focus, that is the requested one: it is
/// already marked as current, and can take a while to accept the focus. Without a focused client
/// there is none.
pub(super) fn current_client(session: &SessionState, focused: Option<Window>) -> Option<Window> {
    let focused = focused?;
    let requested =
        session.focus.pending.as_ref().filter(|pending| {
            pending.origin.and_then(|origin| origin.owner.source()) == Some(focused)
        });
    Some(requested.map_or(focused, |pending| pending.target))
}

/// Record the requested cursor independently of whatever currently owns X focus.
pub(super) fn begin(
    ctx: &mut EventContext<'_, '_>,
    target: Window,
    identity: Option<&SourceIdentity>,
    timestamp: u32,
    kind: ActivationOrigin,
) {
    let origin = focus::observe(ctx.app_ctx, ctx.eve_clients, ctx.sources).ok();
    let now = Instant::now();
    let minimize = ctx.daemon_config.profile.client_minimize_on_switch;
    let name = ctx
        .sources
        .get(target)
        .map_or_else(|| "a closed window".to_string(), ToString::to_string);
    ctx.session_state
        .focus
        .request(target, name.clone(), origin, minimize, kind, now);
    ctx.cycle_state
        .set_current_by_window_with_identity(ctx.sources, target, identity);
    sync_focused_borders(
        ctx.eve_clients,
        ctx.cycle_state,
        ctx.display_config,
        ctx.font_renderer,
        target,
        BorderFocus::Requested,
        "activation requested",
    );

    let map_state = ctx
        .app_ctx
        .conn
        .get_window_attributes(target)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map(|attrs| attrs.map_state);
    debug!(
        generation = ctx.session_state.focus.generation,
        target,
        ?origin,
        ?map_state,
        ?kind,
        minimize,
        timestamp,
        "Requesting activation"
    );
    let result = (|| {
        if minimize {
            unminimize_window(ctx.app_ctx.conn, target)?;
        }
        activate_window(
            ctx.app_ctx.conn,
            ctx.app_ctx.screen,
            ctx.app_ctx.atoms,
            target,
            timestamp,
        )
    })();
    if let Err(error) = result {
        warn!(target, ?kind, %error, "Could not switch to {name}: the request failed");
        ctx.session_state.focus.pending = None;
    } else if kind == ActivationOrigin::Hotkey
        && let Err(error) = refresh_pointer_state(ctx.app_ctx.conn, target, timestamp)
    {
        debug!(target, %error, "Failed to refresh pointer after activation request");
    }
    let _ = ctx.app_ctx.conn.flush();
    reconcile(ctx, Instant::now());
}

/// Minimize only while the confirmed target still explicitly owns focus.
fn minimize_after_confirmation(ctx: &mut EventContext<'_, '_>, pending: &PendingActivation) {
    if !pending.minimize {
        return;
    }
    let mut windows =
        handlers::source_windows_to_minimize(ctx.sources, ctx.display_config, pending.target);
    if pending.kind == ActivationOrigin::Hotkey
        && let Some(manager) =
            crate::x11::get_client_list(ctx.app_ctx.conn, ctx.app_ctx.screen, ctx.app_ctx.atoms)
                .ok()
                .and_then(|windows| {
                    windows.into_iter().find(|&window| {
                        crate::x11::get_window_class(ctx.app_ctx.conn, window, ctx.app_ctx.atoms)
                            .ok()
                            .flatten()
                            .is_some_and(|class| class == MANAGER_WINDOW_CLASS)
                    })
                })
        && manager != pending.target
        && !windows.contains(&manager)
    {
        windows.push(manager);
    }
    for window in windows {
        let observed = focus::observe(ctx.app_ctx, ctx.eve_clients, ctx.sources);
        if observed
            .as_ref()
            .ok()
            .and_then(|focus| focus.explicit_source())
            != Some(pending.target)
        {
            debug!(
                generation = pending.generation,
                target = pending.target,
                ?observed,
                "Stopped minimization: target no longer confirmed"
            );
            break;
        }
        debug!(
            generation = pending.generation,
            target = pending.target,
            window,
            ?observed,
            "Minimizing after confirmed activation"
        );
        if let Err(error) = minimize_window(
            ctx.app_ctx.conn,
            ctx.app_ctx.screen,
            ctx.app_ctx.atoms,
            window,
        ) {
            warn!(window, %error, "Failed to minimize after activation");
        }
    }
}

/// Query current focus; event mode/detail and optimistic borders are never evidence.
pub(super) fn reconcile(ctx: &mut EventContext<'_, '_>, now: Instant) {
    preview_parent::follow_focus(ctx, now);
    let observed = focus::observe(ctx.app_ctx, ctx.eve_clients, ctx.sources);
    // Decide at the time the synchronous focus query completed: a delayed reply must not
    // count as arriving before a deadline. Explicit (future) test clocks stay authoritative.
    let now = now.max(Instant::now());
    let observation = observed.as_ref().ok().copied();
    let target_exists = ctx
        .session_state
        .focus
        .pending
        .as_ref()
        .is_none_or(|pending| {
            ctx.sources.contains(pending.target) || ctx.eve_clients.contains_key(&pending.target)
        });
    if let Some(outcome) = ctx
        .session_state
        .focus
        .outcome(observation, target_exists, now)
        && let Some(pending) = ctx.session_state.focus.pending.take()
    {
        debug!(
            generation = pending.generation,
            target = pending.target,
            ?outcome,
            ?observation,
            "Activation completed"
        );
        let (name, target, kind) = (&pending.name, pending.target, pending.kind);
        let elapsed_ms = now.duration_since(pending.requested_at).as_millis();
        match outcome {
            ActivationOutcome::Confirmed => {
                info!(target, ?kind, elapsed_ms, "Switched to {name}");
                minimize_after_confirmation(ctx, &pending);
            }
            ActivationOutcome::TargetClosed => {
                warn!(
                    target,
                    ?kind,
                    elapsed_ms,
                    "Could not switch to {name}: it was closed"
                );
            }
            ActivationOutcome::TimedOut => {
                warn!(
                    target,
                    ?kind,
                    elapsed_ms,
                    "Could not switch to {name}: it did not get the focus in time"
                );
            }
            ActivationOutcome::WentElsewhere => {
                warn!(
                    target,
                    ?kind,
                    elapsed_ms,
                    "Could not switch to {name}: another window got the focus"
                );
            }
        }
    }

    let Ok(observation) = observed else {
        if !ctx.session_state.focus.observation_failed {
            debug!(error = ?observed.err(), "Focus unresolved; preserving visibility and retrying");
        }
        ctx.session_state.focus.observation_failed = true;
        ctx.session_state.focus.next_probe = Some(now + PROBE_INTERVAL);
        return;
    };
    let runtime = &mut ctx.session_state.focus;
    if runtime.last_observation != Some(observation) || runtime.observation_failed {
        debug!(raw_focus = observation.raw_focus, owner = ?observation.owner, pointer_root = observation.pointer_root, "Observed focus ownership");
    }
    runtime.observation_failed = false;
    runtime.last_observation = Some(observation);
    runtime.next_probe =
        (runtime.pending.is_some() || observation.needs_poll()).then_some(now + PROBE_INTERVAL);

    // The action schedules any focus-loss deadline that the active-preview policy reads.
    let action = visibility_action(
        ctx.session_state,
        ctx.display_config.hide_when_no_focus,
        observation,
        now,
    );
    // Settle the active-preview block before any handler below reconciles previews.
    if ctx.display_config.hide_active {
        let session = &mut *ctx.session_state;
        let retain_during_grace = ctx.display_config.hide_when_no_focus
            && session.focus_loss_deadline.is_some()
            && !session.focus_hidden;
        session
            .preview_visibility
            .observe(observation.owner, retain_during_grace);
    }
    match action {
        VisibilityAction::Restore => handlers::state::restore_focus_visibility(ctx),
        VisibilityAction::Hide => {
            if let Err(error) = handlers::input::cancel_group_drag(ctx, None) {
                warn!(%error, "Failed to restore group drag before focus-loss hide");
            }
            handlers::state::hide_after_focus_loss(ctx);
        }
        VisibilityAction::Keep if ctx.display_config.hide_active => {
            handlers::state::reconcile_previews(ctx);
        }
        VisibilityAction::Keep => {}
    }

    let requested = ctx
        .session_state
        .focus
        .pending
        .as_ref()
        .map(|pending| pending.target);
    // Requests and indirect (frame) ownership never promote minimized rendering; only
    // explicit X focus proves the source is viewable.
    let focused = if let Some(target) = requested {
        Some((target, BorderFocus::Requested))
    } else if !observation.pointer_root {
        match observation.owner {
            FocusOwner::Source(source) | FocusOwner::Frame(source) => {
                let remembered = ctx
                    .sources
                    .remembered_character(source)
                    .map(SourceIdentity::eve);
                ctx.cycle_state.set_current_by_window_with_identity(
                    ctx.sources,
                    source,
                    remembered.as_ref(),
                );
                let kind = if matches!(observation.owner, FocusOwner::Source(_)) {
                    BorderFocus::Observed
                } else {
                    BorderFocus::Requested
                };
                Some((source, kind))
            }
            FocusOwner::Outside(_) | FocusOwner::Root | FocusOwner::None => {
                if let Some(previous) = ctx.cycle_state.get_current_window() {
                    debug!(previous, "Cleared source focus cursor after outside focus");
                    ctx.cycle_state.clear_current_window();
                }
                Some((0, BorderFocus::Requested))
            }
            FocusOwner::Preview(_) => None,
        }
    } else {
        None
    };
    if let Some((window, kind)) = focused {
        sync_focused_borders(
            ctx.eve_clients,
            ctx.cycle_state,
            ctx.display_config,
            ctx.font_renderer,
            window,
            kind,
            "observed focus reconciliation",
        );
    }

    if let Some(source) = observation.explicit_source()
        && let Some(parent) = &mut ctx.session_state.preview_parent
    {
        parent.focus(source, now);
    }
}

/// Whether unmapping or destroying `window` can change focus ownership.
///
/// Tracked sources can end a transaction or lose focus. Any window holding the last observed
/// X focus can revert it; reverting to root/None/PointerRoot also reaches the root window as a
/// focus event, and frame/preview ownership keeps its periodic recheck. Other windows,
/// including our own previews unmapped by focus-loss hiding, cannot.
pub(super) fn structure_change_affects_focus(ctx: &EventContext<'_, '_>, window: Window) -> bool {
    ctx.eve_clients.contains_key(&window)
        || ctx.sources.contains(window)
        || ctx
            .session_state
            .focus
            .last_observation
            .is_some_and(|observation| observation.raw_focus == window)
}

#[derive(Debug, PartialEq, Eq)]
enum VisibilityAction {
    Keep,
    Restore,
    Hide,
}

fn visibility_action(
    session: &mut SessionState,
    hide_enabled: bool,
    observation: FocusObservation,
    now: Instant,
) -> VisibilityAction {
    if observation.owner.source().is_some() {
        session.focus.unresolved_since = None;
        return VisibilityAction::Restore;
    }
    if observation.transient() {
        // Retain this anchor across superseding requests and timeouts.
        session.focus.unresolved_since.get_or_insert(now);
    } else {
        session.focus.unresolved_since = None;
    }
    if hide_enabled && !session.focus_hidden {
        if session.focus_loss_deadline.is_none() {
            session.focus_loss_deadline = Some(now + HIDE_DELAY);
            debug!(deadline = ?session.focus_loss_deadline, grace_since = ?session.focus.unresolved_since, "Scheduled focus-loss hide");
        }
        if hide_deadline(session).is_some_and(|deadline| now >= deadline) {
            return VisibilityAction::Hide;
        }
    }
    VisibilityAction::Keep
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod display_tests;
