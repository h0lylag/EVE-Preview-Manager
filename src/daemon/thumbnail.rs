//! Thumbnail window management
//!
//! Creates and manages X11 overlay windows that display scaled previews of tracked sources.
//! High-level logic that delegates rendering to `renderer::ThumbnailRenderer`.

use anyhow::{Context, Result};
use tracing::debug;
use x11rb::protocol::damage::Damage;
use x11rb::protocol::xproto::{ConnectionExt, Window};

use crate::common::constants::positioning;
use crate::common::types::{Dimensions, Position, SourceIdentity, SourceKind, ThumbnailState};
use crate::config::DisplayConfig;
use crate::x11::AppContext;

use super::damage_metrics::DamageMetrics;
use super::font::FontRenderer;
use super::overlay::OverlayIdentity;
use super::renderer::ThumbnailRenderer;
use super::snapping::Rect;

fn effective_character_name_from<'a>(
    live_name: &'a str,
    remembered_name: Option<&'a str>,
) -> &'a str {
    if !live_name.is_empty() {
        live_name
    } else {
        remembered_name.unwrap_or("")
    }
}

fn pixmap_render_path_enabled_for(
    enabled: bool,
    source_kind: SourceKind,
    live_character_name: &str,
) -> bool {
    enabled && (!matches!(source_kind, SourceKind::Eve) || !live_character_name.is_empty())
}

fn display_character_name_from<'a>(
    live_name: &'a str,
    remembered_name: Option<&'a str>,
    show_logged_out_character_name: bool,
) -> &'a str {
    if !live_name.is_empty() {
        live_name
    } else if show_logged_out_character_name {
        remembered_name.unwrap_or("")
    } else {
        ""
    }
}

fn preview_visible(enabled: bool, render_override: Option<bool>, blocked: bool) -> bool {
    render_override.unwrap_or(enabled) && !blocked
}

/// Result of handling source damage, not a promise of server/GPU completion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DamageUpdate {
    Hidden,
    Static,
    Minimized,
    LiveCaptured,
    LiveUnavailable,
}

#[derive(Debug, Default)]
pub struct InputState {
    pub dragging: bool,
    pub drag_start: Position,
    pub win_start: Position,
    pub snap_targets: Vec<Rect>, // Cached snap targets computed when drag starts
}

#[derive(Debug)]
/// Top-level Thumbnail manager.
///
/// This struct holds the high-level state of a single thumbnail preview, including:
/// - Application state (name, visibility, dragging).
/// - Dimensions and positioning.
/// - Input handling state.
///
/// It delegates actual X11 operations (rendering, window management) to `ThumbnailRenderer`.
pub struct Thumbnail<'a> {
    // === Application state ===
    source_kind: SourceKind,
    pub character_name: String,
    remembered_character_name: Option<String>,
    pub state: ThumbnailState,
    hidden: bool,            // Cached X11 mapping state.
    externally_hidden: bool, // Combined manual, focus, population, and active-preview block.
    pub input_state: InputState,
    pub preview_mode: crate::common::types::PreviewMode,

    // === Current geometry ===
    pub dimensions: Dimensions,

    pub current_position: Position, // Cached position for hit testing

    // === Backend ===
    renderer: ThumbnailRenderer<'a>,
    pub(super) damage_metrics: Option<DamageMetrics>,
}

impl<'a> Thumbnail<'a> {
    /// Creates a new `Thumbnail` instance.
    ///
    /// This initializes both the high-level state and the underlying X11 window/renderer.
    ///
    /// # Arguments
    /// * `ctx` - Application context.
    /// * `character_name` - Live name reported by the source window.
    /// * `remembered_character_name` - Last known EVE character for a logged-out client.
    /// * `src` - Source window ID.
    /// * `font_renderer` - Renderer for shared font resources.
    /// * `position` - Optional initial position (if loaded from config).
    /// * `dimensions` - Initial size.
    /// * `externally_hidden` - Combined manual, focus, single-client, and active-source block at creation.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        ctx: &AppContext<'a>,
        source_kind: SourceKind,
        character_name: String,
        remembered_character_name: Option<String>,
        src: Window,
        display_config: &crate::config::DisplayConfig,
        font_renderer: &FontRenderer,
        position: Option<Position>,
        dimensions: Dimensions,
        preview_mode: crate::common::types::PreviewMode,
        externally_hidden: bool,
    ) -> Result<Self> {
        // Validate dimensions are non-zero
        if dimensions.width == 0 || dimensions.height == 0 {
            return Err(anyhow::anyhow!(
                "Invalid thumbnail dimensions for '{}': {}x{} (must be non-zero)",
                character_name,
                dimensions.width,
                dimensions.height
            ));
        }

        // Query source window geometry
        let src_geom = ctx
            .conn
            .get_geometry(src)
            .context("Failed to send geometry query for source window")?
            .reply()
            .context(format!(
                "Failed to get geometry for source window {} (character: '{}')",
                src, character_name
            ))?;

        // Use saved position OR top-left of the source window with the standard padding.
        let Position { x, y } = position.unwrap_or_else(|| {
            Position::new(
                src_geom.x + positioning::DEFAULT_SPAWN_OFFSET,
                src_geom.y + positioning::DEFAULT_SPAWN_OFFSET,
            )
        });
        let remembered_character_name = remembered_character_name.filter(|name| !name.is_empty());
        let style_character_name =
            effective_character_name_from(&character_name, remembered_character_name.as_deref());
        let display_character_name = display_character_name_from(
            &character_name,
            remembered_character_name.as_deref(),
            display_config.show_logged_out_character_name,
        );

        debug!(
            character = %character_name,
            remembered_character = %remembered_character_name.as_deref().unwrap_or(""),
            x = x,
            y = y,
            width = dimensions.width,
            height = dimensions.height,
            "Creating thumbnail"
        );

        let damage_metrics = DamageMetrics::new_if_enabled();
        let renderer = ThumbnailRenderer::new(
            ctx,
            source_kind,
            style_character_name,
            display_character_name,
            src,
            src_geom.depth,
            display_config,
            font_renderer,
            x,
            y,
            dimensions,
            damage_metrics.is_some(),
        )?;

        let mut thumbnail = Self {
            source_kind,
            character_name,
            remembered_character_name,
            state: ThumbnailState::default(),
            hidden: true,
            externally_hidden,
            input_state: InputState::default(),
            preview_mode,
            dimensions,
            current_position: Position::new(x, y),
            damage_metrics,
            renderer,
        };
        thumbnail.reconcile_visibility(display_config)?;
        Ok(thumbnail)
    }

    pub(super) fn report_damage_metrics(&mut self) {
        let source_window = self.src();
        if let Some(metrics) = &mut self.damage_metrics {
            metrics.report_if_due(self.source_kind, source_window);
        }
    }

    // Accessors

    /// Returns the live display name reported by the source window.
    pub fn live_character_name(&self) -> &str {
        &self.character_name
    }

    pub fn source_kind(&self) -> SourceKind {
        self.source_kind
    }

    /// Returns the remembered session identity synchronized from the source registry.
    pub fn remembered_character_name(&self) -> Option<&str> {
        self.remembered_character_name.as_deref()
    }

    /// Update the cached remembered identity from the source registry.
    pub fn sync_remembered_character_name(&mut self, remembered_character_name: Option<String>) {
        self.remembered_character_name = remembered_character_name.filter(|name| !name.is_empty());
    }

    /// Returns the name used for behavior and per-source settings.
    pub fn effective_character_name(&self) -> &str {
        effective_character_name_from(self.live_character_name(), self.remembered_character_name())
    }

    pub fn effective_source_identity(&self) -> Option<SourceIdentity> {
        let name = self.effective_character_name();
        (!name.is_empty()).then(|| SourceIdentity::new(self.source_kind, name.to_string()))
    }

    /// Returns the label that should be shown on the thumbnail.
    pub fn display_character_name<'b>(&'b self, display_config: &DisplayConfig) -> &'b str {
        display_character_name_from(
            self.live_character_name(),
            self.remembered_character_name(),
            display_config.show_logged_out_character_name,
        )
    }

    fn overlay_identity<'b>(&'b self, display_config: &DisplayConfig) -> OverlayIdentity<'b> {
        OverlayIdentity {
            kind: self.source_kind,
            style: self.effective_character_name(),
            display: self.display_character_name(display_config),
        }
    }

    /// Returns the underlying X11 window ID of the thumbnail.
    pub fn window(&self) -> Window {
        self.renderer.window
    }

    /// Returns the source application window ID.
    pub fn src(&self) -> Window {
        self.renderer.src
    }

    /// Returns the DAMAGE extension object ID tracking the source window.
    pub fn damage(&self) -> Damage {
        self.renderer.damage
    }

    pub fn output_damage(&self) -> Option<Damage> {
        self.renderer.output_damage
    }

    /// Returns the parent window ID, if known.
    pub fn parent(&self) -> Option<Window> {
        self.renderer.parent
    }

    /// Updates the parent window ID (e.g. after a ReparentNotify event).
    pub fn set_parent(&mut self, parent: Option<Window>) {
        self.renderer.set_parent(parent);
    }

    /// Checks if the thumbnail is currently visible (mapped and not hidden).
    pub fn is_visible(&self) -> bool {
        !self.hidden
    }

    /// Sets the visibility of the thumbnail.
    ///
    /// Manages X11 mapping/unmapping and updates cached state after a successful request.
    /// Does NOT modify the logical `state` (Normal/Minimized).
    fn visibility(&mut self, visible: bool) -> Result<()> {
        if self.is_visible() == visible {
            return Ok(());
        }

        if visible {
            self.renderer.map().context(format!(
                "Failed to map window for '{}'",
                self.character_name
            ))?;
        } else {
            self.renderer.unmap().context(format!(
                "Failed to unmap window for '{}'",
                self.character_name
            ))?;
        }
        self.hidden = !visible;
        Ok(())
    }

    /// Update the cached source dimensions (e.g. on ConfigureNotify)
    ///
    /// # NOTE
    /// This is currently a **no-op**. We intentionally do NOT cache dimensions here.
    /// Relying on `ConfigureNotify` for dimensions introduced race conditions with Steam/Xwayland
    /// windows, where the event loop would see valid dimensions but the server would see 1x1.
    ///
    /// Geometry is now queried freshly in `renderer::capture()`.
    pub fn update_source_dimensions(&mut self, _width: u16, _height: u16) {
        // No-op
    }

    /// Moves the thumbnail to a new position and updates the cached state.
    pub fn reposition(&mut self, x: i16, y: i16) -> Result<()> {
        self.renderer.reposition(x, y)?;
        // Update cached position
        self.current_position = Position::new(x, y);
        Ok(())
    }

    /// Queues a move without flushing or changing the cached position.
    pub(super) fn queue_reposition(&self, x: i16, y: i16) -> Result<()> {
        self.renderer.queue_reposition(x, y)?;
        Ok(())
    }

    /// Records a queued position after its shared X11 flush succeeds.
    pub(super) fn confirm_reposition(&mut self, position: Position) {
        self.current_position = position;
    }

    /// Resizes the thumbnail.
    ///
    /// Only performs X11 resize if the dimensions have actually changed.
    pub fn resize(&mut self, width: u16, height: u16) -> Result<()> {
        if self.dimensions.width == width && self.dimensions.height == height {
            return Ok(());
        }

        if width == 0 || height == 0 {
            return Err(anyhow::anyhow!(
                "Invalid resize dimensions for '{}': {}x{}",
                self.character_name,
                width,
                height
            ));
        }

        self.dimensions = crate::common::types::Dimensions::new(width, height);
        let effective_character_name = self.effective_character_name().to_string();
        self.renderer
            .resize(&effective_character_name, width, height)?;
        Ok(())
    }

    /// Rebuilds the overlay and repaints its base so removed marks do not leave pixels behind.
    pub fn border(
        &mut self,
        display_config: &DisplayConfig,
        focused: bool,
        skipped: bool,
        font_renderer: &FontRenderer,
    ) -> Result<()> {
        if self.state.is_minimized() {
            return self.repaint(display_config, font_renderer);
        }
        self.renderer.border(
            display_config,
            self.overlay_identity(display_config),
            self.dimensions,
            focused,
            skipped,
            font_renderer,
        )?;
        self.repaint(display_config, font_renderer)
    }

    /// Sets the thumbnail to "Minimized" state and renders the localized overlay.
    pub fn minimized(
        &mut self,
        display_config: &DisplayConfig,
        font_renderer: &FontRenderer,
    ) -> Result<()> {
        self.state = ThumbnailState::Minimized;
        // Only render if allowed (might be hidden)
        // If hidden, the rendering will happen next time update() is called after reveal
        if self.is_visible() {
            self.renderer.minimized(
                display_config,
                self.overlay_identity(display_config),
                self.dimensions,
                font_renderer,
            )?;
        }
        Ok(())
    }

    /// Update external visibility blocking independently of the current source's render override.
    pub fn set_visibility_blocked(
        &mut self,
        blocked: bool,
        display_config: &DisplayConfig,
        font_renderer: &FontRenderer,
    ) -> Result<()> {
        let was_visible = self.is_visible();
        self.externally_hidden = blocked;
        self.reconcile_visibility(display_config)?;
        // Focus events often leave visibility unchanged; only revelation needs a full repaint.
        if !was_visible && self.is_visible() {
            self.update(display_config, font_renderer)?;
        }
        Ok(())
    }

    fn reconcile_visibility(&mut self, display_config: &DisplayConfig) -> Result<()> {
        let render_override = display_config
            .settings_for(self.source_kind, self.effective_character_name())
            .and_then(|settings| settings.override_render_preview);
        self.visibility(preview_visible(
            display_config.enabled,
            render_override,
            self.externally_hidden,
        ))
    }

    /// Reconciles visibility and repaints permitted thumbnail content and overlay.
    pub fn update(
        &mut self,
        display_config: &DisplayConfig,
        font_renderer: &FontRenderer,
    ) -> Result<()> {
        self.reconcile_visibility(display_config)?;
        self.repaint(display_config, font_renderer)
    }

    fn effective_preview_mode<'b>(
        &'b self,
        display_config: &'b DisplayConfig,
    ) -> &'b crate::common::types::PreviewMode {
        display_config
            .settings_for(self.source_kind, self.effective_character_name())
            .map(|settings| &settings.preview_mode)
            .unwrap_or(&self.preview_mode)
    }

    /// Source damage can only change a visible Live base. Other invalidations use update/border.
    pub(super) fn update_for_damage(
        &mut self,
        display_config: &DisplayConfig,
    ) -> Result<DamageUpdate> {
        self.reconcile_visibility(display_config)?;
        if !self.is_visible() {
            return Ok(DamageUpdate::Hidden);
        }
        if self.state.is_minimized() {
            return Ok(DamageUpdate::Minimized);
        }
        if matches!(
            self.effective_preview_mode(display_config),
            crate::common::types::PreviewMode::Static { .. }
        ) {
            return Ok(DamageUpdate::Static);
        }
        Ok(if self.capture_live()? {
            DamageUpdate::LiveCaptured
        } else {
            DamageUpdate::LiveUnavailable
        })
    }

    /// Restore exposed contents without layering an unchanged overlay over a frozen Live base.
    pub(super) fn update_for_expose(
        &mut self,
        display_config: &DisplayConfig,
        font_renderer: &FontRenderer,
    ) -> Result<()> {
        self.reconcile_visibility(display_config)?;
        if !self.is_visible() {
            return Ok(());
        }
        if self.state.is_minimized()
            || matches!(
                self.effective_preview_mode(display_config),
                crate::common::types::PreviewMode::Static { .. }
            )
        {
            return self.repaint(display_config, font_renderer);
        }
        self.capture_live().map(|_| ())
    }

    /// Damage and Expose leave unavailable Live content untouched; style changes use repaint.
    fn capture_live(&mut self) -> Result<bool> {
        let character_name = self.effective_character_name().to_string();
        let dimensions = self.dimensions;
        if !self.renderer.capture(&character_name, dimensions)? {
            return Ok(false);
        }
        self.renderer.overlay(&character_name, dimensions)?;
        Ok(true)
    }

    fn repaint(
        &mut self,
        display_config: &DisplayConfig,
        font_renderer: &FontRenderer,
    ) -> Result<()> {
        if !self.is_visible() {
            return Ok(());
        }

        let preview_mode = self.effective_preview_mode(display_config);

        match self.state {
            ThumbnailState::Minimized => {
                self.renderer.minimized(
                    display_config,
                    self.overlay_identity(display_config),
                    self.dimensions,
                    font_renderer,
                )?;
            }
            _ => match preview_mode {
                crate::common::types::PreviewMode::Live => {
                    // `renderer.update` returns `Ok(false)` when the source is
                    // unmapped or the window is not yet sized and the capture
                    // was skipped. Keep the frozen base, but still apply a
                    // freshly rebuilt overlay for explicit style invalidations.
                    let character_name = self.effective_character_name().to_string();
                    let dimensions = self.dimensions;
                    self.renderer
                        .set_pixmap_render_path_enabled(pixmap_render_path_enabled_for(
                            display_config.pixmap_render_path_enabled,
                            self.source_kind,
                            self.live_character_name(),
                        ));
                    if !self.renderer.update(&character_name, dimensions)? {
                        self.renderer.overlay(&character_name, dimensions)?;
                    }
                }
                crate::common::types::PreviewMode::Static { color } => {
                    let color_u32 = crate::manager::utils::parse_hex_color(color)
                        .map_err(|_| anyhow::anyhow!("Invalid hex color: {}", color))?;

                    let x_color = x11rb::protocol::render::Color {
                        red: (color_u32.r() as u16) * 257,
                        green: (color_u32.g() as u16) * 257,
                        blue: (color_u32.b() as u16) * 257,
                        alpha: (color_u32.a() as u16) * 257,
                    };

                    self.renderer.update_static(
                        self.effective_character_name(),
                        self.dimensions,
                        x_color,
                    )?;
                }
            },
        }
        Ok(())
    }

    /// Called when character name changes (e.g. login detection update). The remembered
    /// name comes from the source registry; the preview never infers it.
    pub fn set_character_name(
        &mut self,
        new_name: String,
        remembered_character_name: Option<String>,
        new_settings: Option<crate::common::types::CharacterSettings>,
        skipped: bool,
        display_config: &DisplayConfig,
        font_renderer: &FontRenderer,
    ) -> Result<()> {
        self.character_name = new_name;
        self.sync_remembered_character_name(remembered_character_name);

        // Resizing regenerates the overlay pixmap, so rebuild the overlay afterwards.

        if let Some(settings) = new_settings {
            self.reposition(settings.x, settings.y).context(format!(
                "Failed to reposition after character change to '{}'",
                self.character_name
            ))?;

            self.resize(settings.dimensions.width, settings.dimensions.height)
                .context(format!(
                    "Failed to resize after character change to '{}'",
                    self.character_name
                ))?;

            self.preview_mode = settings.preview_mode;
        }

        self.renderer
            .set_display_name(self.display_character_name(display_config))?;
        self.reconcile_visibility(display_config)?;
        self.border(
            display_config,
            self.state.is_focused(),
            skipped,
            font_renderer,
        )
        .context("Failed to repaint after character change")?;

        Ok(())
    }

    /// Checks if a screen coordinate point is inside the thumbnail's bounds.
    ///
    /// Uses cached `current_position` to avoid synchronous X11 roundtrip.
    pub fn is_hovered(&self, x: i16, y: i16) -> bool {
        // Use cached position to avoid synchronous X11 roundtrip
        Rect {
            x: self.current_position.x,
            y: self.current_position.y,
            width: self.dimensions.width,
            height: self.dimensions.height,
        }
        .contains(x, y)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        SourceKind, display_character_name_from, effective_character_name_from,
        pixmap_render_path_enabled_for, preview_visible,
    };

    #[test]
    fn pixmap_path_uses_window_source_for_logged_out_eve_client() {
        assert!(!pixmap_render_path_enabled_for(true, SourceKind::Eve, ""));
    }

    #[test]
    fn pixmap_path_remains_enabled_for_logged_in_eve_and_custom_sources() {
        assert!(pixmap_render_path_enabled_for(
            true,
            SourceKind::Eve,
            "Character"
        ));
        assert!(pixmap_render_path_enabled_for(true, SourceKind::Custom, ""));
        assert!(!pixmap_render_path_enabled_for(
            false,
            SourceKind::Eve,
            "Character"
        ));
    }

    #[test]
    fn effective_name_prefers_live_character() {
        assert_eq!(
            effective_character_name_from("Live", Some("Remembered")),
            "Live"
        );
    }

    #[test]
    fn effective_name_uses_remembered_logged_out_identity() {
        assert_eq!(
            effective_character_name_from("", Some("Remembered")),
            "Remembered"
        );
    }

    #[test]
    fn effective_name_is_empty_for_unidentified_logged_out_identity() {
        assert_eq!(effective_character_name_from("", None), "");
    }

    #[test]
    fn display_name_keeps_live_character_even_when_logged_out_display_is_disabled() {
        assert_eq!(
            display_character_name_from("Live", Some("Remembered"), false),
            "Live"
        );
    }

    #[test]
    fn display_name_hides_remembered_logged_out_identity_when_disabled() {
        assert_eq!(
            display_character_name_from("", Some("Remembered"), false),
            ""
        );
    }

    #[test]
    fn display_name_shows_remembered_logged_out_identity_when_enabled() {
        assert_eq!(
            display_character_name_from("", Some("Remembered"), true),
            "Remembered"
        );
    }

    #[test]
    fn source_override_cannot_bypass_external_hiding() {
        for enabled in [false, true] {
            for render_override in [None, Some(false), Some(true)] {
                assert!(!preview_visible(enabled, render_override, true));
                assert_eq!(
                    preview_visible(enabled, render_override, false),
                    render_override.unwrap_or(enabled)
                );
            }
        }
    }
}
