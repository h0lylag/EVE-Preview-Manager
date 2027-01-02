//! KWin-mode source tracking and scene building.
//!
//! The script reports every normal KWin window. This model decides which are EVE clients
//! or custom sources (with the same rules as the X11 path), where their previews go, and
//! how they look, and turns that into the scene the script draws.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::time::{Duration, Instant};

use anyhow::Result;
use tracing::{debug, info, warn};

use crate::common::color::HexColor;
use crate::common::constants::MANAGER_WINDOW_CLASS;
use crate::common::ipc::ThumbnailSpatialUpdate;
use crate::common::types::{
    CharacterSettings, Dimensions, EveWindowType, Position, PreviewMode, SourceIdentity, SourceKind,
};
use crate::config::profile::CustomWindowRule;
use crate::config::{DaemonConfig, DisplayConfig};
use crate::daemon::activation::ACTIVATION_TIMEOUT;
use crate::daemon::cycle_state::CycleState;
use crate::daemon::handlers::source_windows_to_minimize;
use crate::daemon::hotkeys;
use crate::daemon::preview_visibility::policy_blocks;
use crate::daemon::snapping::{Rect, find_snap_position};
use crate::daemon::source_registry::{SourceRegistry, TrackedSource};
use crate::input::listener::HotkeyCommand;
use crate::x11::is_epm_window_class;

use super::protocol::{Command, MouseButton, PreviewScene, Scene, WindowInfo, WindowKind};

/// Title of every preview window the script creates, so they are never taken as sources.
pub(super) const PREVIEW_TITLE: &str = "eve-preview-manager preview";

/// How long focus may rest outside every source before "hide when EVE loses focus"
/// applies; the X11 path uses the same delay (`activation::HIDE_DELAY`). It bridges the
/// gap while focus passes from one client to another.
const HIDE_DELAY: Duration = Duration::from_millis(100);

/// A KWin window id: the `internalId` UUID, kept as a number so it can key the registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(super) struct KwinId(u128);

impl KwinId {
    /// Parse KWin's `{xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx}` form.
    pub fn parse(text: &str) -> Option<Self> {
        let inner = text.strip_prefix('{')?.strip_suffix('}')?;
        let groups: Vec<&str> = inner.split('-').collect();
        let lengths: Vec<usize> = groups.iter().map(|group| group.len()).collect();
        if lengths != [8, 4, 4, 4, 12] {
            return None;
        }
        let hex: String = groups.concat();
        if !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        u128::from_str_radix(&hex, 16).ok().map(Self)
    }
}

impl fmt::Display for KwinId {
    /// The same form KWin uses (`QUuid::toString`), lowercase.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let hex = format!("{:032x}", self.0);
        write!(
            f,
            "{{{}-{}-{}-{}-{}}}",
            &hex[0..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..32]
        )
    }
}

/// Where a preview goes and what it shows, resolved once per identity.
#[derive(Debug, Clone, PartialEq)]
struct Layout {
    /// The identity the layout was resolved for; a login or logout re-resolves it.
    identity: Option<SourceIdentity>,
    /// See `PreviewScene::revision`.
    revision: u32,
    position: Position,
    dimensions: Dimensions,
    preview_mode: PreviewMode,
    enabled: bool,
}

/// An activation the script has not answered yet.
#[derive(Debug, Clone, Copy)]
struct PendingActivation {
    request: u32,
    window: KwinId,
    /// The active window when the switch was requested.
    origin: Option<KwinId>,
    /// When to stop waiting, in case the command or its answer was lost.
    deadline: Instant,
}

pub(super) struct Model {
    config: DaemonConfig,
    display: DisplayConfig,
    fps: u32,
    /// Xwayland pixels per logical KWin pixel. Everything the model keeps is in Xwayland
    /// pixels, so saved layouts mean the same on both backends; only values going to or
    /// coming from the script are logical.
    scale: f64,
    /// The daemon, its Manager and KWin itself: never sources. Windows of another EPM are
    /// recognized by their class.
    ignored_pids: HashSet<i64>,
    windows: HashMap<KwinId, WindowInfo>,
    sources: SourceRegistry<KwinId>,
    layouts: HashMap<KwinId, Layout>,
    /// The last revision given to a layout. Shared by all of them, so a window that
    /// loses and regains its preview never repeats one.
    last_revision: u32,
    cycle: CycleState<KwinId>,
    /// The last activation sent to the script, until it answers. The cycle position stays
    /// on it meanwhile, so quick key presses advance from the requested source instead of
    /// one that focus is still passing through.
    pending_activation: Option<PendingActivation>,
    /// The last activation's request number. Answers to earlier ones are ignored, even if
    /// they were for the same window.
    last_request: u32,
    active: Option<KwinId>,
    /// Focus has rested outside every source past the hide delay.
    focus_hidden: bool,
    focus_loss_deadline: Option<Instant>,
    /// The source "hide active" applies to: the active source, kept while a focus-loss
    /// hide is pending so its preview does not flash up first (as on X11).
    active_source: Option<KwinId>,
    /// Positions to report to the Manager that no drag produced: sources seen for the
    /// first time, which the Manager then lists, as on X11.
    pending_updates: Vec<ThumbnailSpatialUpdate>,
}

impl Model {
    pub fn new(config: DaemonConfig, fps: u32, ignored_pids: HashSet<i64>) -> Result<Self> {
        let display = config.build_display_config();
        let cycle = CycleState::new(&config.profile)?;
        Ok(Self {
            config,
            display,
            fps,
            scale: 1.0,
            ignored_pids,
            windows: HashMap::new(),
            sources: SourceRegistry::default(),
            layouts: HashMap::new(),
            last_revision: 0,
            cycle,
            pending_activation: None,
            last_request: 0,
            active: None,
            focus_hidden: false,
            focus_loss_deadline: None,
            active_source: None,
            pending_updates: Vec::new(),
        })
    }

    /// Keep skipping what the previous daemon skipped.
    pub fn restore_skipped(&mut self, skipped: HashSet<SourceIdentity>) {
        self.cycle.restore_skipped(skipped);
    }

    pub fn skipped(&self) -> &HashSet<SourceIdentity> {
        self.cycle.skipped()
    }

    pub fn set_ignored_pids(&mut self, pids: HashSet<i64>) {
        self.ignored_pids = pids;
    }

    pub fn set_scale(&mut self, scale: f64) {
        if self.scale != scale {
            info!(scale, "Xwayland scale");
            self.scale = scale;
            // A drop in progress reports a position in the old scale.
            self.last_revision += 1;
            for layout in self.layouts.values_mut() {
                layout.revision = self.last_revision;
            }
        }
    }

    /// A logical KWin coordinate in Xwayland pixels.
    fn to_native(&self, logical: f64) -> i16 {
        clamp_i16(logical * self.scale)
    }

    /// Start over from a full window list (a script start or restart).
    pub fn replace_windows(&mut self, windows: Vec<WindowInfo>, active: Option<&str>) {
        // Windows that are still there keep their remembered character and position.
        let present: HashSet<KwinId> = windows
            .iter()
            .filter_map(|window| KwinId::parse(&window.id))
            .collect();
        let gone: Vec<KwinId> = self
            .sources
            .windows()
            .filter(|id| !present.contains(id))
            .collect();
        for id in gone {
            self.sources.remove(id);
            self.cycle.source_removed(id);
        }
        self.layouts.retain(|id, _| present.contains(id));
        self.windows.clear();
        for window in windows {
            self.upsert(window);
        }
        self.reset_focus(active.and_then(KwinId::parse));
    }

    /// KWin is gone: no window has focus, and no activation will be answered.
    pub fn clear_focus(&mut self) {
        self.reset_focus(None);
    }

    /// Set the active window without a transition to bridge: focus loss applies at once.
    fn reset_focus(&mut self, active: Option<KwinId>) {
        self.pending_activation = None;
        self.active = active;
        self.active_source = self.active.filter(|id| self.sources.contains(*id));
        self.focus_loss_deadline = None;
        self.focus_hidden = self.display.hide_when_no_focus && self.active_source.is_none();
        self.sync_cycle_position();
    }

    /// A window appeared or changed (caption, class or minimized state).
    pub fn upsert(&mut self, window: WindowInfo) {
        let Some(id) = KwinId::parse(&window.id) else {
            debug!(id = %window.id, "Ignoring KWin window with an unreadable id");
            return;
        };
        self.windows.insert(id, window);
        self.observe(id);
        // A window that becomes a source while active (its title came later) counts as focus.
        self.update_focus(Instant::now());
    }

    pub fn remove(&mut self, id: &str) {
        let Some(id) = KwinId::parse(id) else {
            return;
        };
        self.windows.remove(&id);
        self.layouts.remove(&id);
        if self.active == Some(id) {
            self.active = None;
        }
        if self.sources.remove(id).is_some() {
            self.cycle.source_removed(id);
        }
        if self
            .pending_activation
            .is_some_and(|pending| pending.window == id)
        {
            self.pending_activation = None;
        }
        self.update_focus(Instant::now());
    }

    pub fn set_active(&mut self, id: Option<&str>, now: Instant) {
        self.active = id.and_then(KwinId::parse);
        self.update_focus(now);
    }

    /// Follow focus for "hide when EVE loses focus": show at once when a source gains
    /// focus, hide only after focus stays outside every source for `HIDE_DELAY`.
    fn update_focus(&mut self, now: Instant) {
        let active_source = self.active.filter(|id| self.sources.contains(*id));
        if !self.display.hide_when_no_focus || active_source.is_some() {
            self.focus_hidden = false;
            self.focus_loss_deadline = None;
        } else if !self.focus_hidden && self.focus_loss_deadline.is_none() {
            self.focus_loss_deadline = Some(now + HIDE_DELAY);
        }
        let in_grace = self.focus_loss_deadline.is_some() && !self.focus_hidden;
        self.active_source = active_source.or(self
            .active_source
            .filter(|id| in_grace && self.sources.contains(*id)));
        self.sync_cycle_position();
    }

    /// Whether KWin's active window is a source, for "require EVE focus".
    pub fn source_focused(&self) -> bool {
        self.active.is_some_and(|id| self.sources.contains(id))
    }

    /// Cycle from the active source, or from no source while focus is elsewhere.
    fn sync_cycle_position(&mut self) {
        if self.pending_activation.is_some() {
            return;
        }
        match self.active.filter(|id| self.sources.contains(*id)) {
            Some(id) => {
                let remembered = self
                    .sources
                    .remembered_character(id)
                    .map(SourceIdentity::eve);
                self.cycle.set_current_by_window_with_identity(
                    &self.sources,
                    id,
                    remembered.as_ref(),
                );
            }
            None => self.cycle.clear_current_window(),
        }
    }

    /// The script ran an activation. KWin may have refused it, so the cycle position
    /// follows the active window again.
    pub fn activation_done(&mut self, request: u32) {
        if self
            .pending_activation
            .is_some_and(|pending| pending.request == request)
        {
            self.report_activation();
            self.cancel_activation();
        }
    }

    /// Log how the answered activation ended.
    fn report_activation(&self) {
        let Some(pending) = self.pending_activation else {
            return;
        };
        let Some(source) = self.sources.get(pending.window) else {
            return;
        };
        if self.active == Some(pending.window) {
            info!(window = %pending.window, "Switched to {source}");
        } else {
            warn!(window = %pending.window, "Could not switch to {source}: it did not get the focus");
        }
    }

    /// Stop waiting for an activation, for example one that could not be sent.
    pub fn cancel_activation(&mut self) {
        self.pending_activation = None;
        self.sync_cycle_position();
    }

    /// Run a hotkey command. Returns the activation it asks for, if any. Profile
    /// switches are the caller's.
    pub fn hotkey(&mut self, command: &HotkeyCommand) -> Option<Command> {
        match command {
            HotkeyCommand::ToggleSkip => {
                self.toggle_skip();
                None
            }
            HotkeyCommand::TogglePreviews => {
                self.config.runtime_hidden = !self.config.runtime_hidden;
                let hidden = self.config.runtime_hidden;
                info!("Previews {}", if hidden { "hidden" } else { "shown again" });
                None
            }
            HotkeyCommand::SwitchProfile(_) => None,
            HotkeyCommand::CycleGroup { .. }
            | HotkeyCommand::CycleUnidentified(_)
            | HotkeyCommand::ActivateSources(_) => {
                let (id, identity) =
                    hotkeys::cycle_target(command, &mut self.cycle, &self.sources)?;
                let Command::Activate {
                    request,
                    id,
                    mut minimize,
                } = self.request_activation(id, identity.as_ref());
                if self.config.profile.client_minimize_on_switch {
                    // As on X11, a hotkey switch also puts the Manager out of the way.
                    minimize.extend(self.manager_windows());
                }
                Some(Command::Activate {
                    request,
                    id,
                    minimize,
                })
            }
        }
    }

    fn manager_windows(&self) -> impl Iterator<Item = String> + '_ {
        self.windows
            .iter()
            .filter(|(id, window)| {
                window.class == MANAGER_WINDOW_CLASS && !self.sources.contains(**id)
            })
            .map(|(id, _)| id.to_string())
    }

    /// Skip the current source while cycling, or include it again.
    fn toggle_skip(&mut self) {
        let Some(id) = self.current_source() else {
            warn!("Nothing to skip: no EVE client or custom source has the focus");
            return;
        };
        let Some(identity) = self.sources.effective_identity(id) else {
            warn!("Nothing to skip: this client has not shown a character yet");
            return;
        };
        if self.cycle.toggle_skip(&identity) {
            info!("Skipping {} when cycling", identity.name);
        } else {
            info!("Including {} when cycling again", identity.name);
        }
    }

    /// The source a shortcut for the current client acts on. While the source that the user is
    /// leaving is still active, that is the requested one, as on X11
    /// (`activation::current_client`).
    fn current_source(&self) -> Option<KwinId> {
        let active = self.active.filter(|id| self.sources.contains(*id))?;
        let requested = self
            .pending_activation
            .filter(|pending| pending.origin == Some(active));
        Some(requested.map_or(active, |pending| pending.window))
    }

    /// When to call `expire` next: a focus-loss hide or an unanswered activation is due.
    pub fn next_deadline(&self) -> Option<Instant> {
        let activation = self.pending_activation.map(|pending| pending.deadline);
        [self.focus_loss_deadline, activation]
            .into_iter()
            .flatten()
            .min()
    }

    /// Apply whatever is due. Returns whether the scene changed.
    pub fn expire(&mut self, now: Instant) -> bool {
        if let Some(pending) = self.pending_activation
            && now >= pending.deadline
        {
            warn!(?pending, "The KWin script did not answer an activation");
            self.cancel_activation();
        }
        match self.focus_loss_deadline {
            Some(deadline) if now >= deadline => {
                self.focus_loss_deadline = None;
                self.focus_hidden = true;
                true
            }
            _ => false,
        }
    }

    /// The preview a mouse gesture began on, unless it has changed since.
    fn gesture_target(&self, id: &str, revision: u32) -> Option<KwinId> {
        let id = KwinId::parse(id)?;
        let current = self.layouts.get(&id)?.revision;
        if revision != current {
            info!(window = %id, revision, current, "Ignoring a mouse gesture: its preview changed");
            return None;
        }
        Some(id)
    }

    /// A click on a preview: a left click activates its source.
    pub fn click(&mut self, id: &str, revision: u32, button: MouseButton) -> Option<Command> {
        if button != MouseButton::Left {
            return None;
        }
        let id = self
            .gesture_target(id, revision)
            .filter(|id| self.sources.contains(*id))?;
        let identity = self.sources.effective_identity(id);
        Some(self.request_activation(id, identity.as_ref()))
    }

    /// Activate `id`, minimizing the other sources afterwards when "minimize on switch"
    /// is on (exempt sources excepted), and cycle from it next.
    fn request_activation(&mut self, id: KwinId, identity: Option<&SourceIdentity>) -> Command {
        self.last_request += 1;
        self.pending_activation = Some(PendingActivation {
            request: self.last_request,
            window: id,
            origin: self.active,
            deadline: Instant::now() + ACTIVATION_TIMEOUT,
        });
        self.cycle
            .set_current_by_window_with_identity(&self.sources, id, identity);
        let mut minimize = if self.config.profile.client_minimize_on_switch {
            source_windows_to_minimize(&self.sources, &self.display, id)
        } else {
            Vec::new()
        };
        minimize.sort();
        Command::Activate {
            request: self.last_request,
            id: id.to_string(),
            minimize: minimize.iter().map(KwinId::to_string).collect(),
        }
    }

    /// A finished drag: snap to the other visible previews, keep the position, and return
    /// the update to save. Unidentified logged-out clients keep their position unsaved.
    pub fn drag_end(
        &mut self,
        id: &str,
        revision: u32,
        x: f64,
        y: f64,
    ) -> Option<ThumbnailSpatialUpdate> {
        let id = self.gesture_target(id, revision)?;
        let layout = self.layouts.get(&id)?;
        let dragged = Rect {
            x: self.to_native(x),
            y: self.to_native(y),
            width: layout.dimensions.width,
            height: layout.dimensions.height,
        };
        let others: Vec<Rect> = self
            .layouts
            .iter()
            .filter(|(other, _)| **other != id && self.is_visible(**other))
            .map(|(_, other)| Rect {
                x: other.position.x,
                y: other.position.y,
                width: other.dimensions.width,
                height: other.dimensions.height,
            })
            .collect();
        let position = find_snap_position(
            dragged,
            &others,
            self.config.profile.thumbnail_snap_threshold,
        )
        .unwrap_or(Position::new(dragged.x, dragged.y));

        let layout = self.layouts.get_mut(&id)?;
        layout.position = position;
        let source = layout.identity.clone()?;
        let saved = self.config.profile.thumbnail_settings(&source);
        if saved.is_none_or(|saved| saved.position() != position) {
            info!(
                x = position.x,
                y = position.y,
                "Moved the preview of {}",
                source.name
            );
        }
        let update = ThumbnailSpatialUpdate::new(source, position, layout.dimensions);
        self.save_layout(&update);
        Some(update)
    }

    /// Whether the preview of `id` is shown: enabled for its source and not hidden by the
    /// shared hiding policy.
    fn is_visible(&self, id: KwinId) -> bool {
        let (Some(layout), Some(source)) = (self.layouts.get(&id), self.sources.get(id)) else {
            return false;
        };
        layout.enabled
            && !policy_blocks(
                &self.display,
                self.config.runtime_hidden,
                self.focus_hidden,
                self.sources.eve_client_count(),
                source.kind(),
                self.active_source == Some(id),
            )
    }

    /// Admit the window if it is a source, apply title changes, and keep its layout current.
    fn observe(&mut self, id: KwinId) {
        let Some(window) = self.windows.get(&id) else {
            return;
        };
        match self.sources.get(id) {
            Some(TrackedSource::Eve(_)) => {
                // Login, logout or character swap. Other titles leave the session alone.
                if let Some(title) = EveWindowType::from_title(&window.caption) {
                    self.sources
                        .update_character(id, title.character_name().to_string());
                }
            }
            // Admission is final for custom sources, as on X11.
            Some(TrackedSource::Custom { .. }) => {}
            None => {
                let Some(source) = self.identify(window) else {
                    return;
                };
                debug!(window = %id, caption = %window.caption, class = %window.class, "Admitting KWin window");
                self.sources.register(id, source);
            }
        }

        let identity = self.sources.effective_identity(id);
        if self.exceeds_limit(id, identity.as_ref()) {
            debug!(window = %id, "No preview: its custom rule allows a single instance");
            return;
        }
        if self
            .layouts
            .get(&id)
            .is_none_or(|layout| layout.identity != identity)
        {
            self.last_revision += 1;
            let window = &self.windows[&id];
            let layout = self.resolve_layout(
                identity.clone(),
                Position::new(self.to_native(window.x), self.to_native(window.y)),
                self.layouts.get(&id),
            );
            debug!(window = %id, layout = ?layout, "Resolved KWin preview layout");
            if let Some(identity) = identity
                && !self.has_saved_layout(&identity)
            {
                info!(source = ?identity, "First sight of this source; saving its layout");
                let update =
                    ThumbnailSpatialUpdate::new(identity, layout.position, layout.dimensions);
                self.save_layout(&update);
                self.pending_updates.push(update);
            }
            self.layouts.insert(id, layout);
        }
    }

    /// Whether a "Single Instance" rule denies `id` a preview because another window with
    /// its alias has one. As on X11, the window is still a source for cycling.
    fn exceeds_limit(&self, id: KwinId, identity: Option<&SourceIdentity>) -> bool {
        let Some(identity) = identity.filter(|identity| identity.kind.is_custom()) else {
            return false;
        };
        self.custom_rule(&identity.name)
            .is_some_and(|rule| rule.limit)
            && self
                .layouts
                .iter()
                .any(|(other, layout)| *other != id && layout.identity.as_ref() == Some(identity))
    }

    /// Updates for the Manager produced since the last call.
    pub fn take_updates(&mut self) -> Vec<ThumbnailSpatialUpdate> {
        std::mem::take(&mut self.pending_updates)
    }

    fn has_saved_layout(&self, identity: &SourceIdentity) -> bool {
        self.config.profile.thumbnail_settings(identity).is_some()
    }

    /// Keep a position and size, as the X11 path does, keeping the source's other saved settings.
    fn save_layout(&mut self, update: &ThumbnailSpatialUpdate) {
        self.config.profile.update_thumbnail_spatial(
            &update.source,
            update.position,
            update.dimensions,
        );
    }

    /// The same classification as the X11 path: EVE titles first, then custom rules.
    fn identify(&self, window: &WindowInfo) -> Option<TrackedSource> {
        if self.ignored_pids.contains(&window.pid)
            || window.caption == PREVIEW_TITLE
            || is_epm_window_class(&window.class)
        {
            return None;
        }
        if let Some(title) = EveWindowType::from_title(&window.caption) {
            return Some(TrackedSource::eve(title.character_name()));
        }
        self.config
            .profile
            .custom_windows
            .iter()
            .find(|rule| rule.matches(&window.caption, &window.class))
            .map(|rule| TrackedSource::custom(rule.alias.clone()))
    }

    fn custom_rule(&self, alias: &str) -> Option<&CustomWindowRule> {
        self.config
            .profile
            .custom_windows
            .iter()
            .find(|rule| rule.alias == alias)
    }

    /// Position, size, mode and visibility, resolved like the X11 path's
    /// `check_and_create_window`: saved settings, then defaults,
    /// with a custom rule's size and mode taking precedence. A character without saved
    /// settings keeps the size of the preview it logs in on (`previous`), and the position
    /// too when the profile preserves it on a character swap.
    fn resolve_layout(
        &self,
        identity: Option<SourceIdentity>,
        source: Position,
        previous: Option<&Layout>,
    ) -> Layout {
        let (kind, name) = identity.as_ref().map_or((SourceKind::Eve, ""), |identity| {
            (identity.kind, identity.name.as_str())
        });
        let saved = identity
            .as_ref()
            .and_then(|identity| self.config.profile.thumbnail_settings(identity));
        let session = previous
            .filter(|_| self.config.profile.thumbnail_preserve_position_on_swap)
            .map(|layout| layout.position);
        let position = saved
            .map(CharacterSettings::position)
            .or(session)
            .or_else(|| self.config.fallback_new_thumbnail_position(Some(source)))
            .unwrap_or(source);

        let rule = kind.is_custom().then(|| self.custom_rule(name)).flatten();
        let (dimensions, preview_mode) = match (saved, rule) {
            (_, Some(rule)) => (
                Dimensions::new(rule.default_width, rule.default_height),
                rule.preview_mode.clone().unwrap_or_else(|| {
                    saved
                        .map(|settings| settings.preview_mode.clone())
                        .unwrap_or_default()
                }),
            ),
            (Some(settings), None) => (
                self.config.resolve_thumbnail_size(settings.dimensions),
                settings.preview_mode.clone(),
            ),
            (None, None) => (
                previous.map_or_else(
                    || self.config.default_thumbnail_size(),
                    |layout| layout.dimensions,
                ),
                PreviewMode::default(),
            ),
        };

        let enabled = self
            .display
            .settings_for(kind, name)
            .and_then(|settings| settings.override_render_preview)
            .unwrap_or(self.display.enabled);

        Layout {
            identity,
            revision: self.last_revision,
            position,
            dimensions,
            preview_mode,
            enabled,
        }
    }

    /// The full scene for the script.
    pub fn scene(&self, seq: u64) -> Scene {
        let mut previews: Vec<(KwinId, PreviewScene)> = self
            .sources
            .iter()
            .filter_map(|(id, source)| {
                let window = self.windows.get(&id)?;
                let layout = self.layouts.get(&id)?;
                Some((id, self.preview_scene(id, source, window, layout)))
            })
            .collect();
        previews.sort_by_key(|(id, _)| *id);
        Scene {
            seq,
            fps: self.fps,
            previews: previews.into_iter().map(|(_, preview)| preview).collect(),
        }
    }

    fn preview_scene(
        &self,
        id: KwinId,
        source: &TrackedSource,
        window: &WindowInfo,
        layout: &Layout,
    ) -> PreviewScene {
        let profile = &self.config.profile;
        let kind = source.kind();
        let style_name = layout
            .identity
            .as_ref()
            .map_or("", |identity| identity.name.as_str());
        let settings = self.display.settings_for(kind, style_name);
        // A minimized source draws its border as unfocused, as on X11.
        let focused = self.active == Some(id) && !window.minimized;

        let border_size = if focused {
            settings
                .and_then(|s| s.override_active_border_size)
                .unwrap_or(self.display.active_border_size)
        } else {
            settings
                .and_then(|s| s.override_inactive_border_size)
                .unwrap_or(self.display.inactive_border_size)
        };
        let draw_border = border_size > 0 && (focused || self.display.inactive_border_enabled);
        let border_override = settings.and_then(|s| {
            if focused {
                s.override_active_border_color.as_deref()
            } else {
                s.override_inactive_border_color.as_deref()
            }
        });
        let border_color = border_override
            .and_then(HexColor::parse)
            .map(HexColor::argb32)
            .unwrap_or_else(|| {
                if focused {
                    profile_color(&profile.thumbnail_active_border_color, 0xFFFF_0000)
                } else {
                    profile_color(&profile.thumbnail_inactive_border_color, 0)
                }
            });

        let display_name = self.display_name(id, source);
        let (label, label_color) = if display_name.is_empty() {
            (String::new(), self.display.text_color)
        } else {
            let label = settings
                .and_then(|s| s.alias.clone())
                .unwrap_or(display_name);
            let color = settings
                .and_then(|s| s.override_text_color.as_deref())
                .and_then(HexColor::parse)
                .map(HexColor::argb32)
                .unwrap_or(self.display.text_color);
            (label, color)
        };
        let label = if label_color >> 24 == 0 {
            String::new()
        } else {
            label
        };

        let (live, fill) = match &layout.preview_mode {
            PreviewMode::Live => (true, String::new()),
            PreviewMode::Static { color } => (
                false,
                argb_hex(HexColor::parse(color).map_or(0xFF00_0000, HexColor::argb32)),
            ),
        };
        // A preview turned off for its source must not keep KWin rendering that source. One
        // that is only hidden for now keeps its thumbnail, so it reappears at once.
        let live = live && layout.enabled;
        let visible = self.is_visible(id);
        let (label_font, label_font_style) =
            crate::daemon::font::discovery::parse_font_name(&profile.thumbnail_text_font);
        let (x, width) = logical_span(layout.position.x, layout.dimensions.width, self.scale);
        let (y, height) = logical_span(layout.position.y, layout.dimensions.height, self.scale);

        PreviewScene {
            id: id.to_string(),
            revision: layout.revision,
            x,
            y,
            width,
            height,
            content_scale: 1.0 / self.scale,
            visible,
            opacity: f64::from(profile.thumbnail_opacity.min(100)) / 100.0,
            live,
            fill,
            border_width: if draw_border { border_size } else { 0 },
            border_color: argb_hex(border_color),
            label,
            label_color: argb_hex(label_color),
            label_font: label_font.to_string(),
            label_font_style: label_font_style.unwrap_or_default().to_string(),
            label_size: profile.thumbnail_text_size,
            label_x: i32::from(self.display.text_offset.x),
            label_y: i32::from(self.display.text_offset.y),
            skipped: self.cycle.is_skipped(layout.identity.as_ref()),
            minimized: window.minimized,
            minimized_overlay: window.minimized && self.display.minimized_overlay_enabled,
            keep_alive: visible && live && window.kind == WindowKind::Wayland,
        }
    }

    /// The label text before per-source aliases: the live character, a logged-out
    /// client's last character when enabled, or the custom source's alias.
    fn display_name(&self, id: KwinId, source: &TrackedSource) -> String {
        match source {
            TrackedSource::Custom { alias } => alias.clone(),
            TrackedSource::Eve(_) => match self.sources.live_identity(id) {
                Some(identity) => identity.name,
                None if self.display.show_logged_out_character_name => self
                    .sources
                    .remembered_character(id)
                    .unwrap_or_default()
                    .to_string(),
                None => String::new(),
            },
        }
    }
}

/// An Xwayland-pixel span as a logical position and length. KWin places script windows on
/// whole logical pixels, so both edges are rounded: previews that touch still touch.
fn logical_span(start: i16, length: u16, scale: f64) -> (i32, u32) {
    // Both casts are in range: i16 and u16 inputs with a scale of at least 1.
    let edge = |native: f64| (native / scale).round() as i32;
    let first = edge(f64::from(start));
    let last = edge(f64::from(start) + f64::from(length));
    (first, first.abs_diff(last).max(1))
}

fn clamp_i16(value: f64) -> i16 {
    // Saturating float-to-int conversion is the intent: EPM stores positions as i16.
    value
        .round()
        .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16
}

/// A profile color, with the X11 path's fallback when the hex is invalid.
fn profile_color(hex: &str, fallback: u32) -> u32 {
    HexColor::parse(hex).map_or(fallback, HexColor::argb32)
}

/// `#AARRGGBB`, which QML colors accept.
fn argb_hex(argb: u32) -> String {
    format!("#{argb:08x}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::constants::PREVIEW_WINDOW_CLASS;
    use crate::common::types::CharacterSettings;
    use crate::config::profile::{CycleGroup, CycleSlot, Profile};
    use crate::input::listener::CycleDirection;

    const A: &str = "{00000000-0000-0000-0000-00000000000a}";
    const B: &str = "{00000000-0000-0000-0000-00000000000b}";

    fn config(profile: Profile) -> DaemonConfig {
        DaemonConfig {
            profile,
            profile_hotkeys: HashMap::new(),
            runtime_hidden: false,
        }
    }

    fn profile() -> Profile {
        Profile::default_with_name("Test".into(), String::new())
    }

    fn model(profile: Profile) -> Model {
        Model::new(config(profile), 30, HashSet::from([1])).unwrap()
    }

    fn window(id: &str, caption: &str) -> WindowInfo {
        WindowInfo {
            id: id.into(),
            caption: caption.into(),
            class: "exefile.exe".into(),
            pid: 100,
            minimized: false,
            x: 500.0,
            y: 300.0,
            kind: WindowKind::X11,
        }
    }

    fn only_preview(model: &Model) -> PreviewScene {
        let scene = model.scene(1);
        assert_eq!(scene.previews.len(), 1, "{scene:?}");
        scene.previews[0].clone()
    }

    fn revision(model: &Model, id: &str) -> Option<u32> {
        let previews = model.scene(1).previews;
        previews.iter().find(|p| p.id == id).map(|p| p.revision)
    }

    /// A click that begins and ends on the preview as it is now.
    fn click(model: &mut Model, id: &str, button: MouseButton) -> Option<Command> {
        let revision = revision(model, id).unwrap_or_default();
        model.click(id, revision, button)
    }

    /// A drag that begins and ends on the preview as it is now.
    fn drag(model: &mut Model, id: &str, x: f64, y: f64) -> Option<ThumbnailSpatialUpdate> {
        let revision = revision(model, id).unwrap_or_default();
        model.drag_end(id, revision, x, y)
    }

    #[test]
    fn kwin_ids_round_trip_through_kwin_format() {
        let text = "{9f28dfbe-3beb-409e-97bb-9311d1bcda1a}";
        let id = KwinId::parse(text).unwrap();
        assert_eq!(id.to_string(), text);
        assert_eq!(KwinId::parse(&text.to_uppercase()).unwrap(), id);
        for bad in [
            "",
            "{}",
            "9f28dfbe-3beb-409e-97bb-9311d1bcda1a",
            "{9f28dfbe-3beb-409e-97bb-9311d1bcda1}",
            "{9f28dfbe3beb-409e-97bb-9311d1bcda1a0}",
            "{9f28dfbe-3beb-409e-97bb-9311d1bcdaZZ}",
        ] {
            assert_eq!(KwinId::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn eve_windows_are_admitted_and_others_ignored() {
        let mut model = model(profile());
        model.upsert(window(A, "EVE - Alice"));
        model.upsert(window(B, "Firefox"));
        let preview = only_preview(&model);
        assert_eq!(preview.id, A);
        assert_eq!(preview.label, "Alice");
        assert!(preview.live);
        assert!(preview.visible);
    }

    #[test]
    fn epm_own_windows_and_previews_are_never_sources() {
        let mut model = model(profile());
        let mut manager = window(A, "EVE - Looks Like A Client");
        manager.pid = 1; // An ignored pid.
        model.upsert(manager);
        model.upsert(window(B, PREVIEW_TITLE));
        assert!(model.scene(1).previews.is_empty());
    }

    #[test]
    fn a_title_set_after_mapping_admits_the_window() {
        let mut model = model(profile());
        model.upsert(window(A, ""));
        assert!(model.scene(1).previews.is_empty());
        model.upsert(window(A, "EVE"));
        assert_eq!(only_preview(&model).label, "");
        model.upsert(window(A, "EVE - Alice"));
        assert_eq!(only_preview(&model).label, "Alice");
    }

    #[test]
    fn logout_keeps_last_character_only_when_configured() {
        let mut profile = profile();
        profile.thumbnail_show_logged_out_character_name = true;
        let mut shown = model(profile);
        shown.upsert(window(A, "EVE - Alice"));
        shown.upsert(window(A, "EVE"));
        assert_eq!(only_preview(&shown).label, "Alice");

        let mut hidden = model(self::profile());
        hidden.upsert(window(A, "EVE - Alice"));
        hidden.upsert(window(A, "EVE"));
        assert_eq!(only_preview(&hidden).label, "");
    }

    #[test]
    fn saved_settings_place_the_preview_and_new_ones_spawn_near_the_source() {
        let mut profile = profile();
        profile.thumbnail_default_position_enabled = false;
        profile
            .character_thumbnails
            .insert("Alice".into(), CharacterSettings::new(40, 60, 320, 180));
        let mut model = model(profile);
        model.upsert(window(A, "EVE - Alice"));
        model.upsert(window(B, "EVE - Bob"));
        let scene = model.scene(1);
        let alice = &scene.previews[0];
        assert_eq!(
            (alice.x, alice.y, alice.width, alice.height),
            (40, 60, 320, 180)
        );
        let bob = &scene.previews[1];
        let offset = i32::from(crate::common::constants::positioning::DEFAULT_SPAWN_OFFSET);
        assert_eq!((bob.x, bob.y), (500 + offset, 300 + offset));
    }

    #[test]
    fn custom_rules_admit_by_title_or_class() {
        let mut profile = profile();
        let mut rule: CustomWindowRule = serde_json::from_str(
            r#"{"title_pattern":null,"class_pattern":"firefox","alias":"Browser"}"#,
        )
        .unwrap();
        rule.default_width = 200;
        rule.default_height = 100;
        profile.custom_windows.push(rule);
        let mut model = model(profile);
        // Windows can get their class after they appear.
        let mut firefox = window(A, "Dotlan");
        firefox.class = String::new();
        model.upsert(firefox.clone());
        assert!(model.scene(1).previews.is_empty());
        firefox.class = "firefox".into();
        model.upsert(firefox);
        let preview = only_preview(&model);
        assert_eq!(preview.label, "Browser");
        assert_eq!((preview.width, preview.height), (200, 100));
    }

    #[test]
    fn border_follows_the_active_window() {
        let mut profile = profile();
        profile.thumbnail_active_border = true;
        profile.thumbnail_active_border_size = 3;
        profile.thumbnail_active_border_color = "#00ff00".into();
        profile.thumbnail_inactive_border = false;
        let mut model = model(profile);
        model.upsert(window(A, "EVE - Alice"));
        assert_eq!(only_preview(&model).border_width, 0);

        model.set_active(Some(A), Instant::now());
        let preview = only_preview(&model);
        assert_eq!(preview.border_width, 3);
        assert_eq!(preview.border_color, "#ff00ff00");

        let mut minimized = window(A, "EVE - Alice");
        minimized.minimized = true;
        model.upsert(minimized);
        let preview = only_preview(&model);
        assert_eq!(
            preview.border_width, 0,
            "minimized sources draw as unfocused"
        );
        assert!(preview.minimized);
    }

    #[test]
    fn keep_alive_only_for_native_live_previews() {
        let mut model = model(profile());
        let mut native = window(A, "EVE - Alice");
        native.kind = WindowKind::Wayland;
        model.upsert(native);
        model.upsert(window(B, "EVE - Bob"));
        let scene = model.scene(1);
        assert!(scene.previews[0].keep_alive);
        assert!(!scene.previews[1].keep_alive);
    }

    #[test]
    fn removal_and_restart_forget_sources() {
        let mut model = model(profile());
        model.upsert(window(A, "EVE - Alice"));
        model.remove(A);
        assert!(model.scene(1).previews.is_empty());

        model.replace_windows(vec![window(B, "EVE - Bob")], Some(B));
        let preview = only_preview(&model);
        assert_eq!(preview.id, B);
    }

    #[test]
    fn hidden_previews_stay_in_the_scene() {
        let mut config = config(profile());
        config.runtime_hidden = true;
        let mut model = Model::new(config, 30, HashSet::new()).unwrap();
        model.upsert(window(A, "EVE - Alice"));
        assert!(!only_preview(&model).visible);
    }

    #[test]
    fn only_previews_turned_off_for_their_source_drop_the_thumbnail() {
        let mut profile = profile();
        let mut alice = CharacterSettings::new(0, 0, 320, 180);
        alice.override_render_preview = Some(false);
        profile.character_thumbnails.insert("Alice".into(), alice);
        let mut model = model(profile);
        model.upsert(window(A, "EVE - Alice"));
        model.upsert(window(B, "EVE - Bob"));
        model.hotkey(&HotkeyCommand::TogglePreviews);
        let previews = model.scene(1).previews;
        assert!(previews.iter().all(|p| !p.visible));
        assert!(!previews[0].live, "turned off for Alice");
        assert!(previews[1].live, "only hidden for now");

        // Logging in as someone else brings the thumbnail back.
        model.upsert(window(A, "EVE - Carol"));
        assert!(model.scene(1).previews[0].live);
    }

    #[test]
    fn the_label_font_keeps_its_style() {
        for (name, family, style) in [
            ("DejaVu Sans", "DejaVu Sans", ""),
            ("DejaVu Sans Bold Oblique", "DejaVu Sans", "Bold Oblique"),
        ] {
            let mut profile = profile();
            profile.thumbnail_text_font = name.into();
            let mut model = model(profile);
            model.upsert(window(A, "EVE - Alice"));
            let preview = only_preview(&model);
            assert_eq!(preview.label_font, family);
            assert_eq!(preview.label_font_style, style);
        }
    }

    #[test]
    fn focus_loss_hides_after_the_delay_and_focus_shows_at_once() {
        let mut profile = profile();
        profile.thumbnail_hide_not_focused = true;
        let mut model = model(profile);
        model.replace_windows(
            vec![window(A, "EVE - Alice"), window(B, "Firefox")],
            Some(B),
        );
        assert!(
            !only_preview(&model).visible,
            "startup applies focus loss at once"
        );
        assert_eq!(model.next_deadline(), None);

        let now = Instant::now();
        model.set_active(Some(A), now);
        assert!(only_preview(&model).visible);
        assert_eq!(model.next_deadline(), None);

        model.set_active(Some(B), now);
        assert_eq!(model.next_deadline(), Some(now + HIDE_DELAY));
        assert!(
            only_preview(&model).visible,
            "focus may be passing between clients"
        );
        assert!(!model.expire(now));

        // Leaving focus again does not push the deadline back.
        model.set_active(None, now + Duration::from_millis(50));
        assert_eq!(model.next_deadline(), Some(now + HIDE_DELAY));
        assert!(model.expire(now + HIDE_DELAY));
        assert!(!only_preview(&model).visible);
        assert_eq!(model.next_deadline(), None);
    }

    #[test]
    fn focus_loss_is_ignored_unless_configured() {
        let mut model = model(profile());
        model.replace_windows(vec![window(A, "EVE - Alice")], None);
        model.set_active(None, Instant::now());
        assert_eq!(model.next_deadline(), None);
        assert!(only_preview(&model).visible);
    }

    #[test]
    fn hide_active_keeps_blocking_the_last_client_while_focus_loss_is_pending() {
        let mut profile = profile();
        profile.thumbnail_hide_not_focused = true;
        profile.thumbnail_hide_active = true;
        let mut model = model(profile);
        model.replace_windows(
            vec![window(A, "EVE - Alice"), window(B, "EVE - Bob")],
            Some(A),
        );
        let visible = |model: &Model| -> Vec<bool> {
            model.scene(1).previews.iter().map(|p| p.visible).collect()
        };
        assert_eq!(visible(&model), [false, true]);

        let now = Instant::now();
        model.set_active(None, now);
        assert_eq!(
            visible(&model),
            [false, true],
            "no flash of Alice's preview"
        );
        model.expire(now + HIDE_DELAY);
        assert_eq!(visible(&model), [false, false]);

        model.set_active(Some(B), now + HIDE_DELAY);
        assert_eq!(visible(&model), [true, false]);
    }

    #[test]
    fn single_client_and_active_rules_share_the_x11_policy() {
        let mut profile = profile();
        profile.thumbnail_hide_when_single_client = true;
        profile.thumbnail_hide_active = true;
        let mut model = model(profile);
        model.upsert(window(A, "EVE - Alice"));
        assert!(
            !only_preview(&model).visible,
            "a lone client has no preview"
        );

        model.upsert(window(B, "EVE - Bob"));
        model.set_active(Some(A), Instant::now());
        let scene = model.scene(1);
        assert!(
            !scene.previews[0].visible,
            "the active client has no preview"
        );
        assert!(scene.previews[1].visible);
    }

    #[test]
    fn left_click_activates_and_minimizes_the_other_clients_when_configured() {
        let mut profile = profile();
        profile.client_minimize_on_switch = true;
        let mut model = model(profile);
        model.upsert(window(A, "EVE - Alice"));
        model.upsert(window(B, "EVE - Bob"));
        model.upsert(window("{00000000-0000-0000-0000-00000000000c}", "Firefox"));

        assert_eq!(
            click(&mut model, A, MouseButton::Left),
            Some(Command::Activate {
                request: 1,
                id: A.into(),
                minimize: vec![B.into()],
            })
        );
        assert_eq!(click(&mut model, A, MouseButton::Right), None);
        assert_eq!(
            click(
                &mut model,
                "{00000000-0000-0000-0000-00000000000c}",
                MouseButton::Left
            ),
            None,
            "only sources have previews"
        );

        let mut plain = self::model(self::profile());
        plain.upsert(window(A, "EVE - Alice"));
        plain.upsert(window(B, "EVE - Bob"));
        assert_eq!(
            click(&mut plain, B, MouseButton::Left),
            Some(Command::Activate {
                request: 1,
                id: B.into(),
                minimize: Vec::new(),
            })
        );
    }

    #[test]
    fn minimize_on_switch_spares_exempt_clients() {
        let mut profile = profile();
        profile.client_minimize_on_switch = true;
        let mut bob = CharacterSettings::new(0, 0, 320, 180);
        bob.exempt_from_minimize = true;
        profile.character_thumbnails.insert("Bob".into(), bob);
        let mut model = model(profile);
        model.upsert(window(A, "EVE - Alice"));
        model.upsert(window(B, "EVE - Bob"));
        assert_eq!(
            click(&mut model, A, MouseButton::Left),
            Some(Command::Activate {
                request: 1,
                id: A.into(),
                minimize: Vec::new(),
            })
        );
    }

    #[test]
    fn drag_end_snaps_saves_and_reports_the_position() {
        let mut profile = profile();
        profile.thumbnail_snap_threshold = 15;
        profile
            .character_thumbnails
            .insert("Alice".into(), CharacterSettings::new(0, 0, 100, 50));
        profile
            .character_thumbnails
            .insert("Bob".into(), CharacterSettings::new(300, 300, 100, 50));
        let mut model = model(profile);
        model.upsert(window(A, "EVE - Alice"));
        model.upsert(window(B, "EVE - Bob"));
        assert!(model.take_updates().is_empty(), "both sources were known");

        // Dropped 8 px right of Alice's right edge: snaps flush against it.
        let update = drag(&mut model, B, 108.0, 3.0).expect("Bob is identified");
        assert_eq!(update.source.name, "Bob");
        assert_eq!(update.position, Position::new(100, 0));
        assert_eq!(update.dimensions, Dimensions::new(100, 50));
        let bob = &model.scene(1).previews[1];
        assert_eq!((bob.x, bob.y), (100, 0));
        let saved = &model.config.profile.character_thumbnails["Bob"];
        assert_eq!((saved.x, saved.y), (100, 0));

        // Far from everything: kept where dropped.
        let update = drag(&mut model, B, 600.0, 400.0).unwrap();
        assert_eq!(update.position, Position::new(600, 400));
    }

    #[test]
    fn a_gesture_begun_before_a_character_switch_is_ignored() {
        let mut profile = profile();
        profile.thumbnail_snap_threshold = 0;
        for name in ["Alice", "Bob"] {
            profile
                .character_thumbnails
                .insert(name.into(), CharacterSettings::new(300, 300, 100, 50));
        }
        let mut model = model(profile);
        model.upsert(window(A, "EVE - Alice"));
        let pressed = revision(&model, A).unwrap();
        // Unrelated changes leave a gesture alone.
        let mut minimized = window(A, "EVE - Alice");
        minimized.minimized = true;
        model.upsert(minimized);
        model.upsert(window(B, "EVE - Carol"));
        assert_eq!(revision(&model, A), Some(pressed));

        model.upsert(window(A, "EVE - Bob"));
        assert_eq!(model.drag_end(A, pressed, 700.0, 500.0), None);
        assert_eq!(model.click(A, pressed, MouseButton::Left), None);
        let bob = &model.scene(1).previews[0];
        assert_eq!((bob.x, bob.y), (300, 300));

        // Drags and clicks that begin on Bob work.
        let update = drag(&mut model, A, 700.0, 500.0).unwrap();
        assert_eq!(update.source.name, "Bob");
        assert_eq!(update.position, Position::new(700, 500));
        assert!(click(&mut model, A, MouseButton::Left).is_some());
    }

    #[test]
    fn a_gesture_does_not_survive_a_scale_change_or_a_new_preview() {
        let mut model = model(profile());
        model.upsert(window(A, "EVE - Alice"));
        let pressed = revision(&model, A).unwrap();
        model.set_scale(1.0);
        assert_eq!(revision(&model, A), Some(pressed), "the scale is the same");
        model.set_scale(1.5);
        assert_eq!(model.drag_end(A, pressed, 700.0, 500.0), None);

        let pressed = revision(&model, A).unwrap();
        model.remove(A);
        model.upsert(window(A, "EVE - Alice"));
        assert_eq!(model.click(A, pressed, MouseButton::Left), None);
    }

    #[test]
    fn unidentified_previews_move_without_saving() {
        let mut model = model(profile());
        model.upsert(window(A, "EVE"));
        assert_eq!(drag(&mut model, A, 10.0, 20.0), None);
        let preview = only_preview(&model);
        assert_eq!((preview.x, preview.y), (10, 20));
    }

    #[test]
    fn first_sight_of_a_source_is_reported_once() {
        let mut model = model(profile());
        model.upsert(window(A, "EVE - Alice"));
        let updates = model.take_updates();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].source.name, "Alice");
        assert!(
            model
                .config
                .profile
                .character_thumbnails
                .contains_key("Alice")
        );

        model.upsert(window(A, "EVE"));
        model.upsert(window(A, "EVE - Alice"));
        assert!(model.take_updates().is_empty());
    }

    const C: &str = "{00000000-0000-0000-0000-00000000000c}";

    /// Alice, Bob and Carol in one group, with Alice active.
    fn cycling_model(mut profile: Profile) -> Model {
        profile.cycle_groups = vec![CycleGroup {
            name: "Fleet".into(),
            cycle_list: ["Alice", "Bob", "Carol"]
                .map(|name| CycleSlot::Eve(name.into()))
                .into(),
            hotkey_forward: None,
            hotkey_backward: None,
        }];
        let mut model = model(profile);
        model.replace_windows(
            vec![
                window(A, "EVE - Alice"),
                window(B, "EVE - Bob"),
                window(C, "EVE - Carol"),
            ],
            Some(A),
        );
        model
    }

    fn press(model: &mut Model, command: HotkeyCommand) -> Option<String> {
        model
            .hotkey(&command)
            .map(|Command::Activate { id, .. }| id)
    }

    /// The script answers the latest activation.
    fn answer(model: &mut Model) {
        model.activation_done(model.last_request);
    }

    fn cycle_fleet(direction: CycleDirection) -> HotkeyCommand {
        HotkeyCommand::CycleGroup {
            name: "Fleet".into(),
            direction,
        }
    }

    fn forward() -> HotkeyCommand {
        cycle_fleet(CycleDirection::Forward)
    }

    #[test]
    fn cycling_starts_from_the_active_source_and_wraps() {
        let mut model = cycling_model(profile());
        for expected in [B, C, A] {
            assert_eq!(press(&mut model, forward()).as_deref(), Some(expected));
            model.set_active(Some(expected), Instant::now());
            answer(&mut model);
        }
        // The user picks Carol some other way: cycling continues from there.
        model.set_active(Some(C), Instant::now());
        let backward = cycle_fleet(CycleDirection::Backward);
        assert_eq!(press(&mut model, backward).as_deref(), Some(B));
    }

    #[test]
    fn quick_presses_advance_past_activations_still_in_flight() {
        let mut model = cycling_model(profile());
        assert_eq!(press(&mut model, forward()).as_deref(), Some(B));
        assert_eq!(press(&mut model, forward()).as_deref(), Some(C));
        // Reports for the first press arrive only now and must not pull the position back.
        model.set_active(Some(B), Instant::now());
        model.activation_done(1);
        assert_eq!(press(&mut model, forward()).as_deref(), Some(A));
    }

    #[test]
    fn late_answers_do_not_complete_a_repeated_request() {
        let mut model = cycling_model(profile());
        let presses = [B, C, A, B];
        for expected in presses {
            assert_eq!(press(&mut model, forward()).as_deref(), Some(expected));
        }
        // The script works through the first three. The first was for Bob too.
        for (request, id) in (1..).zip(&presses[..3]) {
            model.set_active(Some(id), Instant::now());
            model.activation_done(request);
        }
        assert_eq!(press(&mut model, forward()).as_deref(), Some(C));
    }

    #[test]
    fn a_lost_answer_stops_holding_the_position_after_a_second() {
        let mut model = cycling_model(profile());
        let before = Instant::now();
        assert_eq!(press(&mut model, forward()).as_deref(), Some(B));
        let deadline = model.next_deadline().expect("waiting for the answer");
        assert!(deadline >= before + ACTIVATION_TIMEOUT);
        assert!(!model.expire(deadline - Duration::from_millis(1)));
        assert_eq!(model.next_deadline(), Some(deadline));

        assert!(!model.expire(deadline), "nothing visible changes");
        assert_eq!(model.next_deadline(), None);
        // Alice still has focus, so the next press asks for Bob again.
        assert_eq!(press(&mut model, forward()).as_deref(), Some(B));
    }

    #[test]
    fn a_refused_activation_returns_the_position_to_the_active_source() {
        let mut model = cycling_model(profile());
        assert_eq!(press(&mut model, forward()).as_deref(), Some(B));
        answer(&mut model); // Alice is still active.
        assert_eq!(press(&mut model, forward()).as_deref(), Some(B));
    }

    #[test]
    fn closing_the_requested_source_ends_the_wait() {
        let mut model = cycling_model(profile());
        assert_eq!(press(&mut model, forward()).as_deref(), Some(B));
        model.remove(B);
        model.set_active(Some(C), Instant::now());
        assert_eq!(press(&mut model, forward()).as_deref(), Some(A));
    }

    #[test]
    fn losing_kwin_clears_focus_and_the_pending_activation() {
        let mut profile = profile();
        profile.thumbnail_hide_not_focused = true;
        let mut model = cycling_model(profile);
        assert_eq!(press(&mut model, forward()).as_deref(), Some(B));
        assert!(model.source_focused());

        model.clear_focus();
        assert!(!model.source_focused());
        assert_eq!(model.next_deadline(), None);
        assert!(model.scene(1).previews.iter().all(|p| !p.visible));
        // The unanswered activation no longer holds the cycle position.
        model.set_active(Some(C), Instant::now());
        assert_eq!(press(&mut model, forward()).as_deref(), Some(A));
    }

    #[test]
    fn hotkeys_minimize_the_other_clients_when_configured() {
        let mut profile = profile();
        profile.client_minimize_on_switch = true;
        let mut model = cycling_model(profile);
        assert_eq!(
            model.hotkey(&forward()),
            Some(Command::Activate {
                request: 1,
                id: B.into(),
                minimize: vec![A.into(), C.into()],
            })
        );
    }

    #[test]
    fn toggle_skip_marks_the_active_source_and_cycling_passes_it() {
        let mut model = cycling_model(profile());
        model.set_active(Some(B), Instant::now());
        assert_eq!(press(&mut model, HotkeyCommand::ToggleSkip), None);
        let skipped = |model: &Model| -> Vec<bool> {
            model.scene(1).previews.iter().map(|p| p.skipped).collect()
        };
        assert_eq!(skipped(&model), [false, true, false]);
        model.set_active(Some(A), Instant::now());
        assert_eq!(press(&mut model, forward()).as_deref(), Some(C));

        // With no source active there is nothing to skip.
        answer(&mut model);
        model.set_active(None, Instant::now());
        press(&mut model, HotkeyCommand::ToggleSkip);
        assert_eq!(skipped(&model), [false, true, false]);
    }

    #[test]
    fn toggle_skip_acts_on_the_requested_source_until_focus_arrives() {
        let mut model = cycling_model(profile());
        assert_eq!(press(&mut model, forward()).as_deref(), Some(B));
        press(&mut model, HotkeyCommand::ToggleSkip);
        assert_eq!(
            model.skipped(),
            &HashSet::from([SourceIdentity::eve("Bob")])
        );

        // Focus went to a third source instead, so that one is current.
        model.set_active(Some(C), Instant::now());
        press(&mut model, HotkeyCommand::ToggleSkip);
        assert!(model.skipped().contains(&SourceIdentity::eve("Carol")));
    }

    #[test]
    fn what_the_previous_daemon_skipped_stays_skipped() {
        let mut model = cycling_model(profile());
        model.restore_skipped(HashSet::from([SourceIdentity::eve("Bob")]));
        assert!(model.scene(1).previews[1].skipped);
        assert_eq!(press(&mut model, forward()).as_deref(), Some(C));
    }

    #[test]
    fn windows_of_another_epm_are_never_sources() {
        let mut profile = profile();
        let rule = r#"{"title_pattern":"Preview","class_pattern":null,"alias":"Any"}"#;
        profile
            .custom_windows
            .push(serde_json::from_str(rule).unwrap());
        let mut model = model(profile);
        model.upsert(window(A, "A Preview"));
        for class in [MANAGER_WINDOW_CLASS, PREVIEW_WINDOW_CLASS] {
            model.upsert(WindowInfo {
                class: class.into(),
                ..window(B, "EVE Preview Manager")
            });
        }
        assert_eq!(only_preview(&model).id, A);
    }

    #[test]
    fn toggle_previews_hides_and_restores() {
        let mut model = cycling_model(profile());
        press(&mut model, HotkeyCommand::TogglePreviews);
        assert!(model.scene(1).previews.iter().all(|p| !p.visible));
        press(&mut model, HotkeyCommand::TogglePreviews);
        assert!(model.scene(1).previews.iter().all(|p| p.visible));
    }

    #[test]
    fn a_shared_direct_hotkey_alternates_between_its_sources() {
        let mut model = cycling_model(profile());
        let command = HotkeyCommand::ActivateSources(vec![
            SourceIdentity::eve("Alice"),
            SourceIdentity::eve("Carol"),
        ]);
        for expected in [C, A] {
            let activation = model.hotkey(&command);
            assert!(
                matches!(&activation, Some(Command::Activate { id, .. }) if id == expected),
                "{activation:?}"
            );
            model.set_active(Some(expected), Instant::now());
            answer(&mut model);
        }
    }

    #[test]
    fn only_sources_count_as_eve_focus() {
        let mut model = cycling_model(profile());
        model.upsert(window("{00000000-0000-0000-0000-00000000000d}", "Firefox"));
        assert!(model.source_focused());
        model.set_active(
            Some("{00000000-0000-0000-0000-00000000000d}"),
            Instant::now(),
        );
        assert!(!model.source_focused());
        model.set_active(None, Instant::now());
        assert!(!model.source_focused());
    }

    #[test]
    fn saved_layouts_are_xwayland_pixels_on_a_scaled_session() {
        let mut profile = profile();
        profile.thumbnail_snap_threshold = 0;
        profile
            .character_thumbnails
            .insert("Alice".into(), CharacterSettings::new(30, 60, 250, 140));
        profile
            .character_thumbnails
            .insert("Bob".into(), CharacterSettings::new(280, 60, 250, 140));
        let mut model = model(profile);
        model.set_scale(1.5);
        model.upsert(window(A, "EVE - Alice"));
        model.upsert(window(B, "EVE - Bob"));
        let scene = model.scene(1);
        let (alice, bob) = (&scene.previews[0], &scene.previews[1]);
        assert_eq!((alice.x, alice.y), (20, 40));
        assert_eq!((alice.width, alice.height), (167, 93));
        assert_eq!(
            alice.x + i32::try_from(alice.width).unwrap(),
            bob.x,
            "previews that touch in Xwayland pixels still touch"
        );
        assert_eq!(alice.content_scale, 1.0 / 1.5);

        // A drop is reported in logical pixels and saved in Xwayland pixels.
        let update = drag(&mut model, A, 200.0, 100.0).unwrap();
        assert_eq!(update.position, Position::new(300, 150));
        assert_eq!(update.dimensions, Dimensions::new(250, 140));
        let alice = &model.scene(2).previews[0];
        assert_eq!((alice.x, alice.y), (200, 100));
    }

    /// Two windows matching one "Single Instance" custom rule with the alias "Browser".
    fn two_browsers() -> Model {
        let mut profile = profile();
        let mut rule: CustomWindowRule = serde_json::from_str(
            r#"{"title_pattern":null,"class_pattern":"firefox","alias":"Browser"}"#,
        )
        .unwrap();
        rule.limit = true;
        profile.custom_windows.push(rule);
        let mut model = model(profile);
        for id in [A, B] {
            model.upsert(browser(id));
        }
        model
    }

    fn browser(id: &str) -> WindowInfo {
        WindowInfo {
            class: "firefox".into(),
            ..window(id, "Some page")
        }
    }

    #[test]
    fn a_single_instance_rule_shows_one_preview_and_hands_it_over() {
        let mut model = two_browsers();
        assert_eq!(only_preview(&model).id, A);
        model.upsert(browser(A));
        assert_eq!(only_preview(&model).id, A, "the preview stays put");

        model.remove(A);
        model.upsert(browser(B));
        assert_eq!(only_preview(&model).id, B);
    }

    #[test]
    fn a_new_character_keeps_the_preview_it_logs_in_on() {
        let mut moved = model(profile());
        moved.upsert(window(A, "EVE"));
        drag(&mut moved, A, 900.0, 700.0);
        moved.upsert(window(A, "EVE - Brand New"));
        let preview = only_preview(&moved);
        assert_eq!((preview.x, preview.y), (900, 700));
        let updates = moved.take_updates();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].position, Position::new(900, 700));

        for preserve in [true, false] {
            let mut profile = profile();
            profile.thumbnail_preserve_position_on_swap = preserve;
            profile
                .character_thumbnails
                .insert("Alice".into(), CharacterSettings::new(40, 60, 320, 180));
            let mut swapped = model(profile);
            swapped.upsert(window(A, "EVE - Alice"));
            swapped.upsert(window(A, "EVE"));
            swapped.upsert(window(A, "EVE - Brand New"));
            let preview = only_preview(&swapped);
            assert_eq!((preview.width, preview.height), (320, 180));
            assert_eq!((preview.x, preview.y) == (40, 60), preserve);
        }
    }

    #[test]
    fn a_repeated_hello_keeps_what_is_known_about_open_windows() {
        let mut profile = profile();
        profile.thumbnail_show_logged_out_character_name = true;
        let mut model = model(profile);
        model.upsert(window(A, "EVE - Alice"));
        model.upsert(window(A, "EVE"));
        model.upsert(window(B, "EVE"));
        drag(&mut model, B, 900.0, 700.0);

        model.replace_windows(vec![window(A, "EVE"), window(B, "EVE")], None);
        let previews = model.scene(1).previews;
        assert_eq!(previews[0].label, "Alice");
        assert_eq!((previews[1].x, previews[1].y), (900, 700));
    }

    #[test]
    fn a_hotkey_switch_also_minimizes_the_manager_when_configured() {
        const MANAGER: &str = "{00000000-0000-0000-0000-00000000000e}";
        for minimize_on_switch in [true, false] {
            let mut profile = profile();
            profile.client_minimize_on_switch = minimize_on_switch;
            let mut model = cycling_model(profile);
            let mut manager = window(MANAGER, "EVE Preview Manager");
            manager.class = MANAGER_WINDOW_CLASS.into();
            manager.pid = 1; // An ignored pid.
            model.upsert(manager);

            let minimized = |command: Option<Command>| -> bool {
                let Some(Command::Activate { minimize, .. }) = command else {
                    panic!("no activation");
                };
                minimize.contains(&MANAGER.to_string())
            };
            assert_eq!(minimized(model.hotkey(&forward())), minimize_on_switch);
            assert!(!minimized(click(&mut model, A, MouseButton::Left)));
        }
    }
}
