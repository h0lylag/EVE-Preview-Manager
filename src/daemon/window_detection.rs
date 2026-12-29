//! EVE window detection and thumbnail creation logic

use anyhow::{Context, Result};
use tracing::debug;
use x11rb::connection::Connection;
use x11rb::errors::ReplyError;
use x11rb::protocol::ErrorKind;
use x11rb::protocol::xproto::*;

use crate::common::constants;
use std::collections::HashMap;

use crate::common::ipc::{DaemonMessage, ThumbnailSpatialUpdate};
use crate::common::types::{CharacterSettings, Dimensions, Position, SourceIdentity, SourceKind};
use crate::config::profile::CustomWindowRule;
use crate::x11::{
    AppContext, get_window_class, get_window_title, is_window_eve, is_window_minimized,
};

use super::dispatcher::EventContext;
use super::preview_visibility::VisibilityContext;
use super::source_registry::TrackedSource;
use super::thumbnail::Thumbnail;

/// Where a source is on the desktop, for placing a preview that has no position of its own.
/// Its geometry won't do: that is relative to the window manager's frame around it.
pub(super) fn source_window_position(ctx: &AppContext, window: Window) -> Option<Position> {
    ctx.conn
        .translate_coordinates(window, ctx.screen.root, 0, 0)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map(|origin| Position::new(origin.dst_x, origin.dst_y))
}

/// Identity of a detected EVE client or configured custom source.
#[derive(Debug, Clone)]
pub struct WindowIdentity {
    pub name: String,
    pub kind: SourceKind,
    pub rule: Option<CustomWindowRule>,
}

impl WindowIdentity {
    pub fn new_eve(name: String) -> Self {
        Self {
            name,
            kind: SourceKind::Eve,
            rule: None,
        }
    }

    pub fn new_custom(name: String, rule: CustomWindowRule) -> Self {
        Self {
            name,
            kind: SourceKind::Custom,
            rule: Some(rule),
        }
    }

    pub fn source_identity(&self) -> SourceIdentity {
        SourceIdentity::new(self.kind, self.name.clone())
    }

    /// What the source registry admits this window as.
    pub fn tracked_source(&self) -> TrackedSource {
        match self.kind {
            SourceKind::Eve => TrackedSource::eve(self.name.clone()),
            SourceKind::Custom => TrackedSource::custom(self.name.clone()),
        }
    }

    pub fn is_eve(&self) -> bool {
        self.kind.is_eve()
    }

    pub fn is_custom(&self) -> bool {
        self.kind.is_custom()
    }
}

/// Exclude daemon-owned windows, and the previews and Manager windows of any EPM instance.
/// Check before initial subscriptions and again after matching, before tracking.
fn should_ignore_source_window(ctx: &AppContext, window: Window) -> Result<bool> {
    let prop = match ctx
        .conn
        .get_property(
            false,
            window,
            ctx.atoms.net_wm_pid,
            AtomEnum::CARDINAL,
            0,
            1,
        )
        .context(format!("Failed to query _NET_WM_PID for {}", window))?
        .reply()
    {
        Ok(prop) => prop,
        Err(ReplyError::X11Error(error)) if error.error_kind == ErrorKind::Window => {
            return Ok(true); // The candidate disappeared before it could be inspected.
        }
        Err(error) => {
            return Err(error).context(format!("Failed to read _NET_WM_PID for {}", window));
        }
    };

    // EWMH defines a PID as one CARDINAL/32. Missing or malformed properties
    // provide no ownership information; still check the thumbnail class below.
    if prop.type_ == u32::from(AtomEnum::CARDINAL)
        && prop.bytes_after == 0
        && prop.value.len() == constants::x11::PID_PROPERTY_SIZE
        && prop.value32().and_then(|mut values| values.next()) == Some(std::process::id())
    {
        return Ok(true);
    }

    Ok(get_window_class(ctx.conn, window, ctx.atoms)?
        .is_some_and(|class| crate::x11::is_epm_window_class(&class)))
}

/// Identify a window as either an EVE client or a Custom Source, and subscribe to its events.
/// Registration records the identity once the window is admitted.
pub fn identify_window(
    ctx: &AppContext,
    window: Window,
    custom_rules: &[CustomWindowRule],
) -> Result<Option<WindowIdentity>> {
    if should_ignore_source_window(ctx, window)? {
        return Ok(None);
    }

    // Add identity notifications without dropping this connection's existing
    // subscriptions.
    let attributes = match ctx
        .conn
        .get_window_attributes(window)
        .context(format!("Failed to query event mask for {}", window))?
        .reply()
    {
        Ok(attributes) => attributes,
        Err(ReplyError::X11Error(error)) if error.error_kind == ErrorKind::Window => {
            return Ok(None);
        }
        Err(error) => {
            return Err(error).context(format!("Failed to read event mask for {}", window));
        }
    };
    // InputOnly windows (including evdev's timestamp helper) have no drawable
    // content and must never become preview sources, even under broad rules.
    // X11 CreateWindow: https://www.x.org/releases/X11R7.7/doc/xproto/x11protocol.html
    if attributes.class == WindowClass::INPUT_ONLY {
        return Ok(None);
    }
    let event_mask = attributes.your_event_mask;
    if !event_mask.contains(EventMask::PROPERTY_CHANGE) {
        ctx.conn.change_window_attributes(
            window,
            &ChangeWindowAttributesAux::new().event_mask(event_mask | EventMask::PROPERTY_CHANGE),
        )?;
    }

    let identity = if let Some(eve_window) = is_window_eve(ctx.conn, window, ctx.atoms)? {
        // A different client can finish setting ownership metadata while we read
        // the title. Recheck before returning an identity.
        if should_ignore_source_window(ctx, window)? {
            return Ok(None);
        }

        let character_name = eve_window.character_name().to_string();
        debug!(window, character = %character_name, "Confirmed EVE Client");
        WindowIdentity::new_eve(character_name)
    } else if let Some(identity) = match_custom_rule(ctx, window, custom_rules)? {
        identity
    } else {
        return Ok(None);
    };

    // The caller tracks the window from here on, with or without a preview. We need:
    // - FOCUS_CHANGE: To detect when it gains/loses focus (for borders)
    // - PROPERTY_CHANGE: To detect name/state changes
    // - STRUCTURE_NOTIFY: To detect destruction/unmapping, also inside a frame
    // - VISIBILITY_CHANGE: To detect that it and every window around it are mapped
    // One that is already gone would never report that, and must not be tracked.
    match ctx
        .conn
        .change_window_attributes(
            window,
            &ChangeWindowAttributesAux::new().event_mask(
                EventMask::PROPERTY_CHANGE
                    | EventMask::FOCUS_CHANGE
                    | EventMask::STRUCTURE_NOTIFY
                    | EventMask::VISIBILITY_CHANGE,
            ),
        )?
        .check()
    {
        Ok(()) => Ok(Some(identity)),
        Err(ReplyError::X11Error(error)) if error.error_kind == ErrorKind::Window => Ok(None),
        Err(error) => Err(error).with_context(|| format!("Failed to subscribe to window {window}")),
    }
}

/// Match configured custom-source rules against the window's current title and class.
/// Admitted custom sources use this directly, so an EVE-like title cannot reclassify them.
pub(super) fn match_custom_rule(
    ctx: &AppContext,
    window: Window,
    custom_rules: &[CustomWindowRule],
) -> Result<Option<WindowIdentity>> {
    if custom_rules.is_empty() {
        return Ok(None);
    }
    let wm_name = get_window_title(ctx.conn, window, ctx.atoms)?;
    let wm_class = get_window_class(ctx.conn, window, ctx.atoms)
        .ok()
        .flatten()
        .unwrap_or_default();

    for rule in custom_rules {
        // Validation: If a pattern (title/class) is defined in the rule,
        // it acts as a strict filter that MUST match the window.
        let matches_title = rule
            .title_pattern
            .as_ref()
            .map(|p| wm_name.to_lowercase().contains(&p.to_lowercase()))
            .unwrap_or(false);

        let matches_class = rule
            .class_pattern
            .as_ref()
            .map(|p| wm_class.to_lowercase().contains(&p.to_lowercase()))
            .unwrap_or(false); // If rule has class pattern, it MUST match

        // Logic: Rule matches if...
        // - Title defined AND matches (AND Class is None OR matches)
        // - Class defined AND matches (AND Title is None OR matches)
        // Essentially, whatever criteria are defined must be satisfied.

        let mut matched = true;

        if rule.title_pattern.is_some() && !matches_title {
            matched = false;
        }
        if rule.class_pattern.is_some() && !matches_class {
            matched = false;
        }
        // If neither is defined, it's a catch-all? No, Manager enforces at least one.
        if rule.title_pattern.is_none() && rule.class_pattern.is_none() {
            matched = false;
        }

        if matched {
            // EPM publishes PID/class before its title. Another instance may have
            // completed that setup since the initial exclusion check.
            if should_ignore_source_window(ctx, window)? {
                return Ok(None);
            }

            debug!(
                window = window,
                alias = %rule.alias,
                title = %wm_name,
                class = %wm_class,
                "Identified Custom Source"
            );
            return Ok(Some(WindowIdentity::new_custom(
                rule.alias.clone(),
                rule.clone(),
            )));
        }
    }

    Ok(None)
}

/// Create the preview of a source, unless it should have none. The caller registers the source
/// first, because it counts even without a preview.
pub(super) fn check_and_create_window<'a>(
    ctx: &mut EventContext<'a, '_>,
    window: Window,
    identity: &WindowIdentity,
) -> Result<Option<Thumbnail<'a>>> {
    let AppContext { conn, atoms, .. } = *ctx.app_ctx;
    // Utility windows and docks of an application are not its window. Minimized ones are allowed.
    if identity.is_custom() && !crate::x11::is_normal_window(conn, window, atoms).unwrap_or(true) {
        debug!(window = window, alias = %identity.name, "Skipping non-normal custom source (utility/dock)");
        return Ok(None);
    }

    if identity.rule.as_ref().is_some_and(|r| r.limit) {
        // Check if any EXISTING thumbnail has the same name
        if ctx
            .eve_clients
            .values()
            .any(|t| t.source_kind().is_custom() && t.character_name == identity.name)
        {
            debug!(
                window = window,
                alias = %identity.name,
                "Skipping duplicate custom source (limit enabled)"
            );
            return Ok(None);
        }
    }

    let remembered_character_name = ctx.sources.remembered_character(window).map(str::to_string);
    let character_name = identity.name.clone();
    let effective_character_name = if character_name.is_empty() {
        remembered_character_name.as_deref().unwrap_or("")
    } else {
        character_name.as_str()
    };

    let source = SourceIdentity::new(identity.kind, effective_character_name.to_string());
    let saved = ctx.daemon_config.profile.thumbnail_settings(&source);
    let position = saved.map(CharacterSettings::position).or_else(|| {
        ctx.daemon_config
            .fallback_new_thumbnail_position(source_window_position(ctx.app_ctx, window))
    });

    // Custom-source render overrides come from the rule when build_display_config()
    // merges it with saved per-source settings.
    let force_enable = ctx
        .display_config
        .settings_for(identity.kind, effective_character_name)
        .and_then(|s| s.override_render_preview)
        .unwrap_or(false);

    if !ctx.display_config.enabled && !force_enable {
        return Ok(None);
    }

    // Get dimensions: From settings, OR from Rule (if custom), OR default
    let (dimensions, preview_mode) = if let Some(settings) = saved {
        // Use saved settings, but let Custom Rule override dimensions if present
        let dims = if let Some(rule) = &identity.rule {
            Dimensions::new(rule.default_width, rule.default_height)
        } else {
            ctx.daemon_config
                .resolve_thumbnail_size(settings.dimensions)
        };
        // Use rule preview_mode if set, otherwise fallback to saved setting
        let mode = if let Some(rule) = &identity.rule
            && let Some(rule_mode) = &rule.preview_mode
        {
            rule_mode.clone()
        } else {
            settings.preview_mode.clone()
        };
        (dims, mode)
    } else {
        // No saved settings
        if let Some(rule) = &identity.rule {
            // Use Custom Rule defaults
            (
                Dimensions::new(rule.default_width, rule.default_height),
                rule.preview_mode.clone().unwrap_or_default(),
            )
        } else {
            (
                ctx.daemon_config.default_thumbnail_size(),
                crate::common::types::PreviewMode::default(),
            )
        }
    };

    if ctx.display_config.hide_active {
        ctx.session_state
            .preview_visibility
            .mark_unconfirmed(window);
    }
    let visibility = VisibilityContext::new(
        ctx.display_config,
        ctx.daemon_config,
        ctx.session_state,
        ctx.sources.eve_client_count(),
    );
    let blocked = ctx
        .session_state
        .preview_visibility
        .blocked(window, identity.kind, &visibility);
    let creation = (|| -> Result<Thumbnail<'a>> {
        let mut thumbnail = Thumbnail::new(
            ctx.app_ctx,
            identity.kind,
            character_name.clone(),
            remembered_character_name,
            window,
            ctx.display_config,
            ctx.font_renderer,
            position,
            dimensions,
            preview_mode,
            blocked,
        )
        .context(format!(
            "Failed to create thumbnail for '{}' (window {})",
            character_name, window
        ))?;

        if is_window_minimized(conn, window, atoms).unwrap_or(false) {
            thumbnail.minimized(ctx.display_config, ctx.font_renderer)?;
        }
        // The creation/startup border repaint and preview Expose supply the initial image.
        // Capture keeps fresh map-state/geometry guards for fleeting or unavailable sources.

        debug!(
            window = window,
            character = %character_name,
            is_custom = identity.is_custom(),
            "Created thumbnail"
        );
        Ok(thumbnail)
    })();
    if creation.is_err() {
        ctx.session_state.preview_visibility.creation_failed(window);
    }
    creation.map(Some)
}

/// Keep a source's place and size, and send them to the Manager so that it can be configured.
pub(super) fn publish_source(
    ctx: &mut EventContext,
    source: SourceIdentity,
    position: Position,
    size: Dimensions,
) {
    ctx.daemon_config
        .profile
        .update_thumbnail_spatial(&source, position, size);
    let (name, is_custom) = (source.name.clone(), source.kind.is_custom());
    let _ = ctx.status_tx.send(DaemonMessage::PositionsChanged {
        updates: vec![ThumbnailSpatialUpdate::new(source, position, size)],
    });
    let _ = ctx
        .status_tx
        .send(DaemonMessage::CharacterDetected { name, is_custom });
}

/// Publish a new source while previews are turned off, with the place and size its preview would
/// get.
pub(super) fn discover_without_preview(
    ctx: &mut EventContext,
    window: Window,
    source: SourceIdentity,
) {
    let config = &*ctx.daemon_config;
    if source.name.is_empty() || config.profile.thumbnail_settings(&source).is_some() {
        return;
    }
    let size = config.default_thumbnail_size();
    let position = config
        .fallback_new_thumbnail_position(source_window_position(ctx.app_ctx, window))
        .unwrap_or_default();
    publish_source(ctx, source, position, size);
}

/// Find the EVE clients and custom sources that are already open, and create their previews.
/// `characters` is what the previous daemon knew about the clients.
pub(super) fn scan_eve_windows(
    ctx: &mut EventContext,
    characters: &HashMap<Window, String>,
) -> Result<()> {
    let app_ctx = ctx.app_ctx;
    // NOTE: Use _NET_CLIENT_LIST (EWMH) rather than query_tree(root) to get application
    // window IDs. Under reparenting WMs (e.g. KWin), query_tree(root) returns WM frame
    // windows whose properties (WM_CLASS, WM_NAME) don't match app rules, causing custom
    // sources and EVE clients to go undetected on daemon startup.
    let windows = crate::x11::get_client_list(app_ctx.conn, app_ctx.screen, app_ctx.atoms)
        .context("Failed to get the open windows")?;

    let mut detected = Vec::new();
    for window in windows {
        match identify_window(app_ctx, window, &ctx.daemon_config.profile.custom_windows) {
            // A rejected identity contradicts an earlier admission, so no preview may use it.
            Ok(Some(identity)) => {
                if ctx.sources.register(window, identity.tracked_source()) {
                    if let Some(character) = characters.get(&window) {
                        ctx.sources.recall(window, character);
                    }
                    detected.push((window, identity));
                }
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(window, %error, "Failed to identify window during scan");
            }
        }
    }

    // The whole initial population is registered before any preview can map, so the
    // first preview already knows whether it is the only EVE client.
    for (window, identity) in detected {
        match check_and_create_window(ctx, window, &identity) {
            Ok(Some(thumbnail)) => {
                if let Some(source) = thumbnail.effective_source_identity() {
                    let (position, size) = (thumbnail.current_position, thumbnail.dimensions);
                    let profile = &mut ctx.daemon_config.profile;
                    if profile.thumbnail_settings(&source).is_some() {
                        profile.update_thumbnail_spatial(&source, position, size);
                    } else if !identity.name.is_empty() {
                        // Only a character on the screen is new. One recalled for a login screen
                        // was deleted in the Manager, or belongs to another profile.
                        publish_source(ctx, source, position, size);
                    }
                }
                ctx.eve_clients.insert(window, thumbnail);
            }
            Ok(None) => {
                if !ctx.display_config.enabled {
                    discover_without_preview(ctx, window, identity.source_identity());
                }
            }
            Err(error) => {
                tracing::warn!(window, %error, "Failed to create thumbnail during scan");
            }
        }
    }

    app_ctx
        .conn
        .flush()
        .context("Failed to flush X11 connection after creating thumbnails")
}

#[cfg(test)]
mod tests;
