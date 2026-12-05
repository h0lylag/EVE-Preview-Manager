//! Daemon Thumbnail Renderer
//!
//! Handles low-level X11 window creation, rendering, and resource management.

use anyhow::{Context, Result};
use tracing::{debug, error, info, warn};
use x11rb::connection::Connection;
use x11rb::protocol::composite::{ConnectionExt as CompositeExt, Redirect};
use x11rb::protocol::damage::{
    ConnectionExt as DamageExt, Damage, ReportLevel as DamageReportLevel,
};
use x11rb::protocol::render::{
    ConnectionExt as RenderExt, CreatePictureAux, PictOp, Pictformat, Picture, Repeat, Transform,
};
use x11rb::protocol::xproto::*;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperExt;

use crate::common::constants::x11;
use crate::common::types::{Dimensions, SourceKind};
use crate::x11::{AppContext, to_fixed};

use super::font::FontRenderer;
use super::overlay::{OverlayIdentity, OverlayRenderer};
use crate::config::DisplayConfig;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RenderSource {
    Window,
    Pixmap,
    StagedPixmap,
}

fn default_render_source(pixmap_render_path_enabled: bool) -> RenderSource {
    if pixmap_render_path_enabled {
        RenderSource::StagedPixmap
    } else {
        RenderSource::Window
    }
}

fn resolve_render_source(source: &str, source_window: Window) -> Result<RenderSource> {
    let source = source.to_lowercase();
    if source == "staged-pixmap" {
        return Ok(RenderSource::StagedPixmap);
    }
    if let Some(target) = source.strip_prefix("staged-pixmap:") {
        let target = target
            .parse::<Window>()
            .context("EPM_RENDER_SOURCE staged-pixmap target must be a decimal X11 window ID")?;
        return Ok(if target == source_window {
            RenderSource::StagedPixmap
        } else {
            RenderSource::Window
        });
    }

    match source.as_str() {
        "window" => Ok(RenderSource::Window),
        "pixmap" => Ok(RenderSource::Pixmap),
        other => anyhow::bail!(
            "Unsupported EPM_RENDER_SOURCE '{}'; expected 'window', 'pixmap', or 'staged-pixmap[:WINDOW_ID]'",
            other
        ),
    }
}

#[derive(Debug)]
/// Handles low-level X11 window creation, rendering, and resource management.
///
/// This struct is responsible for:
/// - Creating and managing the X11 thumbnail window.
/// - Setting window properties (opacity, input masks, PID).
/// - Compositing the source window and overlay onto the thumbnail window.
/// - Handling X11 resource cleanup via `Drop`.
pub struct ThumbnailRenderer<'a> {
    // === X11 Window Handles ===
    /// The X11 window ID for the clickable thumbnail.
    pub window: Window,
    /// The source X11 window ID.
    pub src: Window,
    /// The parent window ID, if the source window has been reparented (e.g. by a window manager).
    pub parent: Option<Window>,
    /// The DAMAGE extension handle used to track updates to the source window.
    pub damage: Damage,
    /// Optional DAMAGE handle used to observe updates to the thumbnail window.
    pub output_damage: Option<Damage>,
    root: Window,

    // === X11 Render Resources (private, owned resources) ===
    src_picture: Picture,
    src_format: Pictformat,
    render_filter: &'static str,
    pixmap_render_path_enabled: bool,
    source_pixmap: Option<(Pixmap, Picture, u16, u16, String)>,
    staging_pixmap: Option<(Pixmap, Picture, u16, u16)>,
    source_pixmap_stale: bool,
    composite_version_queried: bool,
    source_redirected: bool,
    dst_picture: Picture,

    // === Overlay Renderer (handles text, border, pixmap) ===
    overlay: OverlayRenderer<'a>,

    // === Borrowed Dependencies (private, references to app context) ===
    pub conn: &'a RustConnection,
    pub atoms: &'a crate::x11::CachedAtoms,
}

impl<'a> ThumbnailRenderer<'a> {
    pub fn set_parent(&mut self, parent: Option<Window>) {
        self.parent = parent;
    }

    pub fn set_pixmap_render_path_enabled(&mut self, enabled: bool) {
        if enabled && !self.pixmap_render_path_enabled {
            self.source_pixmap_stale = true;
        }
        self.pixmap_render_path_enabled = enabled;
    }

    /// Create and configure the X11 window
    fn create_window(
        ctx: &AppContext,
        character_name: &str,
        x: i16,
        y: i16,
        dimensions: Dimensions,
    ) -> Result<Window> {
        let window = ctx
            .conn
            .generate_id()
            .context("Failed to generate X11 window ID")?;
        ctx.conn
            .create_window(
                ctx.screen.root_depth,
                window,
                ctx.screen.root,
                x,
                y,
                dimensions.width,
                dimensions.height,
                0,
                WindowClass::INPUT_OUTPUT,
                ctx.screen.root_visual,
                &CreateWindowAux::new()
                    .override_redirect(x11::OVERRIDE_REDIRECT)
                    .event_mask(
                        EventMask::SUBSTRUCTURE_NOTIFY
                            | EventMask::EXPOSURE
                            | EventMask::BUTTON_PRESS
                            | EventMask::BUTTON_RELEASE
                            | EventMask::POINTER_MOTION,
                    ),
            )
            .context(format!(
                "Failed to create thumbnail window for '{}'",
                character_name
            ))?;

        Ok(window)
    }

    fn set_window_title(
        conn: &RustConnection,
        atoms: &crate::x11::CachedAtoms,
        window: Window,
        display_character_name: &str,
    ) -> Result<()> {
        let title = format!("EPM Thumbnail - {}", display_character_name);

        conn.change_property8(
            PropMode::REPLACE,
            window,
            atoms.net_wm_name,
            atoms.utf8_string,
            title.as_bytes(),
        )
        .context(format!(
            "Failed to update _NET_WM_NAME for '{}'",
            display_character_name
        ))?;

        conn.change_property8(
            PropMode::REPLACE,
            window,
            atoms.wm_name,
            AtomEnum::STRING,
            title.as_bytes(),
        )
        .context(format!(
            "Failed to update WM_NAME for '{}'",
            display_character_name
        ))?;

        Ok(())
    }

    /// Setup window properties (title, opacity, WM_CLASS, always-on-top, PID)
    fn setup_window_properties(
        ctx: &AppContext,
        window: Window,
        opacity: u32,
        character_name: &str,
        display_character_name: &str,
    ) -> Result<()> {
        // Publish PID and class before the title or mapping. Source detection
        // rechecks ownership after matching, including during another instance's setup.
        let pid = std::process::id();
        ctx.conn
            .change_property32(
                PropMode::REPLACE,
                window,
                ctx.atoms.net_wm_pid,
                AtomEnum::CARDINAL,
                &[pid],
            )
            .context(format!(
                "Failed to set _NET_WM_PID for '{}'",
                character_name
            ))?;

        // Set opacity
        ctx.conn
            .change_property32(
                PropMode::REPLACE,
                window,
                ctx.atoms.net_wm_window_opacity,
                AtomEnum::CARDINAL,
                &[opacity],
            )
            .context(format!(
                "Failed to set window opacity for '{}'",
                character_name
            ))?;

        // Set WM_CLASS
        ctx.conn
            .change_property8(
                PropMode::REPLACE,
                window,
                ctx.atoms.wm_class,
                AtomEnum::STRING,
                b"eve-preview-thumbnail\0eve-preview-thumbnail\0",
            )
            .context(format!("Failed to set WM_CLASS for '{}'", character_name))?;

        Self::set_window_title(ctx.conn, ctx.atoms, window, display_character_name)?;

        // Set always-on-top
        ctx.conn
            .change_property32(
                PropMode::REPLACE,
                window,
                ctx.atoms.net_wm_state,
                AtomEnum::ATOM,
                &[ctx.atoms.net_wm_state_above],
            )
            .context(format!(
                "Failed to set window always-on-top for '{}'",
                character_name
            ))?;

        // Thumbnail applies visibility policy before the first map.

        Ok(())
    }

    /// Create render pictures and resources
    fn create_render_resources(
        ctx: &AppContext,
        window: Window,
        src: Window,
        src_depth: u8,
        character_name: &str,
    ) -> Result<(Picture, Pictformat, &'static str, Picture)> {
        // Determine source format based on window depth
        let src_format = if src_depth == 32 {
            info!(character = %character_name, depth = src_depth, format = "ARGB32", "Using ARGB format for source window");
            ctx.formats.argb
        } else {
            // Default to RGB (usually 24-bit)
            // If it's not 32 or root depth, this might still be wrong, but it covers standard cases.
            debug!(character = %character_name, depth = src_depth, format = "RGB24", "Using RGB format for source window");
            ctx.formats.rgb
        };

        // EVE's XWayland window can host its rendered surface in a child window.
        let src_picture = ctx
            .conn
            .generate_id()
            .context("Failed to generate ID for source picture")?;

        ctx.conn
            .render_create_picture(
                src_picture,
                src,
                src_format,
                &CreatePictureAux::new()
                    .repeat(Repeat::PAD)
                    .subwindowmode(SubwindowMode::INCLUDE_INFERIORS),
            )
            .context(format!(
                "Failed to create source picture for '{}'",
                character_name
            ))?;

        // Nearest avoids edge interpolation while testing the XRender path on Cinnamon.
        let render_filter = std::env::var("EPM_RENDER_FILTER")
            .unwrap_or_else(|_| "bilinear".to_string())
            .to_lowercase();
        let render_filter = match render_filter.as_str() {
            "bilinear" => "bilinear",
            "nearest" => "nearest",
            other => anyhow::bail!(
                "Unsupported EPM_RENDER_FILTER '{}'; expected 'bilinear' or 'nearest'",
                other
            ),
        };
        ctx.conn
            .render_set_picture_filter(src_picture, render_filter.as_bytes(), &[])
            .context(format!(
                "Failed to set {} filter for '{}'",
                render_filter, character_name
            ))?;

        // Destination picture
        let dst_picture = ctx
            .conn
            .generate_id()
            .context("Failed to generate ID for destination picture")?;
        ctx.conn
            .render_create_picture(
                dst_picture,
                window,
                ctx.formats.rgb,
                &CreatePictureAux::new(),
            )
            .context(format!(
                "Failed to create destination picture for '{}'",
                character_name
            ))?;

        Ok((src_picture, src_format, render_filter, dst_picture))
    }

    /// Create damage tracking for source window
    fn create_damage_tracking(
        ctx: &AppContext,
        src: Window,
        character_name: &str,
    ) -> Result<Damage> {
        let damage = ctx
            .conn
            .generate_id()
            .context("Failed to generate ID for damage tracking")?;
        // Coalesce a burst of damaged rectangles into one capture per damage cycle.
        ctx.conn
            .damage_create(damage, src, DamageReportLevel::NON_EMPTY)
            .context(format!(
                "Failed to create damage tracking for '{}' (check DAMAGE extension)",
                character_name
            ))?;
        Ok(damage)
    }

    fn create_output_damage_tracking(
        ctx: &AppContext,
        window: Window,
        character_name: &str,
    ) -> Result<Damage> {
        let damage = ctx
            .conn
            .generate_id()
            .context("Failed to generate ID for output damage tracking")?;
        ctx.conn
            .damage_create(damage, window, DamageReportLevel::NON_EMPTY)
            .context(format!(
                "Failed to create output damage tracking for '{}'",
                character_name
            ))?;
        Ok(damage)
    }

    /// Creates a new `ThumbnailRenderer`.
    ///
    /// # Arguments
    /// * `ctx` - The application context containing X11 connection and config.
    /// * `character_name` - Effective character name for logging and styling.
    /// * `src` - The source window ID to render as a thumbnail.
    /// * `src_depth` - The depth of the source window (to select correct Render format).
    /// * `font_renderer` - Renderer for text overlays.
    /// * `x`, `y` - Initial screen coordinates.
    /// * `dimensions` - Initial size of the thumbnail.
    ///
    /// # Errors
    /// Returns an error if any X11 resource creation fails (window, pictures, pixmaps).
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        ctx: &AppContext<'a>,
        source_kind: SourceKind,
        character_name: &str,
        display_character_name: &str,
        src: Window,
        src_depth: u8,
        display_config: &crate::config::DisplayConfig,
        font_renderer: &FontRenderer,
        x: i16,
        y: i16,
        dimensions: Dimensions,
        track_output_damage: bool,
    ) -> Result<Self> {
        // Create window and setup properties
        let window = Self::create_window(ctx, character_name, x, y, dimensions)?;

        // RAII guard to automatically destroy the window if initialization fails partially
        // This ensures we don't leak orphaned windows if we error out before returning the valid Thumbnail struct
        struct WindowGuard<'a> {
            conn: &'a RustConnection,
            window: Window,
            character_name: String,
            should_cleanup: bool,
        }

        impl Drop for WindowGuard<'_> {
            fn drop(&mut self) {
                if self.should_cleanup {
                    if let Err(e) = self.conn.destroy_window(self.window) {
                        error!(
                            window = self.window,
                            character = %self.character_name,
                            error = %e,
                            "Failed to cleanup window after initialization failure"
                        );
                    }
                    // Flush to ensure cleanup is sent to server
                    let _ = self.conn.flush();
                }
            }
        }

        let mut window_guard = WindowGuard {
            conn: ctx.conn,
            window,
            character_name: character_name.to_string(),
            should_cleanup: true,
        };

        Self::setup_window_properties(
            ctx,
            window,
            display_config.opacity,
            character_name,
            display_character_name,
        )?;

        // Create rendering resources
        let (src_picture, src_format, render_filter, dst_picture) =
            Self::create_render_resources(ctx, window, src, src_depth, character_name)?;

        // Create overlay renderer
        let overlay = OverlayRenderer::new(
            ctx.conn,
            display_config,
            ctx.formats,
            font_renderer,
            ctx.screen.root,
            dimensions,
            OverlayIdentity {
                kind: source_kind,
                style: character_name,
                display: display_character_name,
            },
        )?;

        // Setup damage tracking
        let damage = Self::create_damage_tracking(ctx, src, character_name)?;
        let output_damage = track_output_damage
            .then(|| Self::create_output_damage_tracking(ctx, window, character_name))
            .transpose()?;

        let renderer = Self {
            // X11 Window Handles
            window,
            src,
            parent: {
                // Proactively check for existing parent (handle already-running windowed clients)
                match ctx.conn.query_tree(src) {
                    Ok(cookie) => match cookie.reply() {
                        Ok(reply) => {
                            if reply.parent != ctx.screen.root {
                                info!(
                                    window = src,
                                    parent = reply.parent,
                                    "Detected existing parent for window"
                                );
                                Some(reply.parent)
                            } else {
                                None
                            }
                        }
                        Err(e) => {
                            tracing::warn!("Failed to get query_tree reply: {:?}", e);
                            None
                        }
                    },
                    Err(e) => {
                        tracing::warn!("Failed to send query_tree: {:?}", e);
                        None
                    }
                }
            },
            damage,
            output_damage,
            root: ctx.screen.root,

            // X11 Render Resources
            src_picture,
            src_format,
            render_filter,
            pixmap_render_path_enabled: display_config.pixmap_render_path_enabled,
            source_pixmap: None,
            staging_pixmap: None,
            source_pixmap_stale: false,
            composite_version_queried: false,
            source_redirected: false,
            dst_picture,

            // Overlay
            overlay,

            // Borrowed Dependencies
            conn: ctx.conn,
            atoms: ctx.atoms,
        };

        // Success! Disable cleanup guard since Thumbnail's Drop will handle it now
        window_guard.should_cleanup = false;

        Ok(renderer)
    }

    /// Maps the thumbnail window, making it visible on screen.
    pub fn map(&self) -> Result<()> {
        self.conn.map_window(self.window)?.check()?;
        Ok(())
    }

    /// Unmaps the thumbnail window, hiding it from screen.
    pub fn unmap(&self) -> Result<()> {
        self.conn.unmap_window(self.window)?.check()?;
        Ok(())
    }

    /// Captures the current content of the source window and composites it into the thumbnail.
    ///
    /// This applies the necessary scaling transform to fit the source content into the thumbnail dimensions.
    /// Returns whether a source composite was queued; false preserves the safety skip.
    ///
    /// # Returns
    /// `Ok(true)` when the capture completed, `Ok(false)` when the source was
    /// unmapped or the window was not yet sized and the capture was skipped.
    /// The caller should retry on the next update cycle — the thumbnail keeps
    /// its current content in the meantime.
    ///
    /// # Errors
    /// Returns an error if X11 composite operations fail.
    pub fn capture(&mut self, character_name: &str, dimensions: Dimensions) -> Result<bool> {
        // Pipeline the fresh queries instead of waiting before sending the next.
        let attr_cookie = self.conn.get_window_attributes(self.src)?;
        let geom_cookie = match self.conn.get_geometry(self.src) {
            Ok(cookie) => cookie,
            Err(error) => {
                attr_cookie.discard_reply_and_errors();
                return Err(error.into());
            }
        };
        let dst_geom_cookie = match self.conn.get_geometry(self.window) {
            Ok(cookie) => cookie,
            Err(error) => {
                attr_cookie.discard_reply_and_errors();
                geom_cookie.discard_reply_and_errors();
                return Err(error.into());
            }
        };
        let attrs = match attr_cookie.reply() {
            Ok(attrs) => attrs,
            Err(error) => {
                geom_cookie.discard_reply_and_errors();
                dst_geom_cookie.discard_reply_and_errors();
                return Err(error.into());
            }
        };
        let geom = match geom_cookie.reply() {
            Ok(geom) => geom,
            Err(error) => {
                dst_geom_cookie.discard_reply_and_errors();
                return Err(error.into());
            }
        };
        let dst_geom = dst_geom_cookie.reply()?;

        // SAFETY: Check map state to prevent crashing KWin/Xwayland.
        // Attempting to composite from an unmapped window (even with valid size)
        // triggers a "Double free or corruption" crash in glamor/Xwayland.
        if attrs.map_state != MapState::VIEWABLE {
            // Debug logging for capture issues
            tracing::trace!(
                character = character_name,
                src_window = self.src,
                "Skipping capture of unmapped window"
            );
            return Ok(false); // Skip capture to prevent crash
        }

        // NOTE: Query geometry fresh every frame.
        // Do NOT rely on cached dimensions (e.g., from ConfigureNotify).
        // Steam/Proton windows race between events and actual state, leading to
        // invalid reads if we trust the cache. Always ask the server.
        // Query source window geometry fresh
        let src_width = geom.width;
        let src_height = geom.height;

        // Query the *actual* thumbnail window geometry from the server. The WM
        // (e.g. Cinnamon tiling) can resize our window away from the requested
        // `dimensions`, and the dst picture is attached to the live window. If we
        // composite/transform using the stale requested size, the extra rows/cols the
        // window actually has are never written -> the "black band" at the bottom.
        // Always size the composite region and the transform to the real window.
        let dst_width = dst_geom.width;
        let dst_height = dst_geom.height;

        // Debug logging for capture issues
        tracing::trace!(
            character = character_name,
            src_window = self.src,
            width = src_width,
            height = src_height,
            "Capturing source window"
        );

        // Safety Check: Skip capture if window is effectively empty/unmapped to avoid X server crashes
        // A 1x1 window (like seen with Firefox initially) can crash X11 drivers when used in Render operations
        if src_width <= 1 || src_height <= 1 {
            tracing::debug!(
                character = character_name,
                width = src_width,
                height = src_height,
                "Skipping capture of 1x1/empty window (likely not mapped yet)"
            );
            return Ok(false);
        }
        if dst_width <= 1 || dst_height <= 1 {
            tracing::trace!(
                character = character_name,
                width = dst_width,
                height = dst_height,
                "Thumbnail window not yet sized; skipping capture"
            );
            return Ok(false);
        }

        let render_source = match std::env::var("EPM_RENDER_SOURCE") {
            Ok(render_source) => resolve_render_source(&render_source, self.src)?,
            Err(_) => default_render_source(self.pixmap_render_path_enabled),
        };
        let source_picture = match render_source {
            RenderSource::Window => self.src_picture,
            RenderSource::Pixmap => {
                self.ensure_named_source_pixmap(character_name, src_width, src_height)?
            }
            RenderSource::StagedPixmap => {
                self.stage_source_window(character_name, src_width, src_height, geom.depth)?
            }
        };

        // Legacy transform-based path (known to leave a black band in some setups).
        let transform = Transform {
            matrix11: to_fixed(src_width.max(1) as f32 / dst_width.max(1) as f32),
            matrix22: to_fixed(src_height.max(1) as f32 / dst_height.max(1) as f32),
            matrix33: to_fixed(1.0),
            ..Default::default()
        };
        self.conn
            .render_set_picture_transform(source_picture, transform)
            .context(format!("Failed to set transform for '{}'", character_name))?;
        self.conn
            .render_composite(
                PictOp::SRC,
                source_picture,
                0u32,
                self.dst_picture,
                0,
                0,
                0,
                0,
                0,
                0,
                dst_width,
                dst_height,
            )
            .context(format!(
                "Failed to composite source window for '{}'",
                character_name
            ))?;

        // Optional diagnostic for the Cinnamon/mutter windowed-mode black-strip issue.
        // Enable with EPM_DEBUG_PIXELS=1. Logs capture geometry and pixel-probes the
        // bottom strip of both the source (EVE) window and the thumbnail so the black
        // bar can be localised to either the captured source or the composited output.
        self.debug_capture(character_name, dimensions, src_width, src_height);

        Ok(true)
    }

    fn ensure_staging_pixmap(
        &mut self,
        character_name: &str,
        width: u16,
        height: u16,
        depth: u8,
    ) -> Result<Picture> {
        if let Some((_, picture, current_width, current_height)) = self.staging_pixmap
            && current_width == width
            && current_height == height
        {
            return Ok(picture);
        }

        let pixmap = self
            .conn
            .generate_id()
            .context("Failed to generate staging pixmap ID")?;
        self.conn
            .create_pixmap(depth, pixmap, self.src, width, height)
            .context(format!(
                "Failed to create staging pixmap for '{}'",
                character_name
            ))?
            .check()
            .context(format!(
                "Failed to allocate staging pixmap for '{}'",
                character_name
            ))?;

        let picture = self
            .conn
            .generate_id()
            .context("Failed to generate staging picture ID")?;
        let create_picture = self
            .conn
            .render_create_picture(
                picture,
                pixmap,
                self.src_format,
                &CreatePictureAux::new().repeat(Repeat::PAD),
            )
            .context(format!(
                "Failed to create staging picture for '{}'",
                character_name
            ))?;
        if let Err(error) = create_picture.check() {
            if let Err(cleanup_error) = self.conn.free_pixmap(pixmap) {
                error!(pixmap, error = %cleanup_error, "Failed to free rejected staging pixmap");
            }
            return Err(error).context(format!(
                "Failed to create staging picture for '{}'",
                character_name
            ));
        }

        let set_filter = self
            .conn
            .render_set_picture_filter(picture, self.render_filter.as_bytes(), &[])
            .context(format!(
                "Failed to set filter on staging picture for '{}'",
                character_name
            ))?;
        if let Err(error) = set_filter.check() {
            if let Err(cleanup_error) = self.conn.render_free_picture(picture) {
                error!(picture, error = %cleanup_error, "Failed to free rejected staging picture");
            }
            if let Err(cleanup_error) = self.conn.free_pixmap(pixmap) {
                error!(pixmap, error = %cleanup_error, "Failed to free rejected staging pixmap");
            }
            return Err(error).context(format!(
                "Failed to set filter on staging picture for '{}'",
                character_name
            ));
        }

        if let Some((previous_pixmap, previous_picture, _, _)) = self
            .staging_pixmap
            .replace((pixmap, picture, width, height))
        {
            if let Err(error) = self.conn.render_free_picture(previous_picture) {
                error!(
                    picture = previous_picture,
                    error = %error,
                    "Failed to free previous staging picture"
                );
            }
            if let Err(error) = self.conn.free_pixmap(previous_pixmap) {
                error!(
                    pixmap = previous_pixmap,
                    error = %error,
                    "Failed to free previous staging pixmap"
                );
            }
        }

        info!(
            source_window = self.src,
            pixmap,
            width,
            height,
            character = %character_name,
            "Created staging pixmap for INCLUDE_INFERIORS rendering"
        );
        Ok(picture)
    }

    fn stage_source_window(
        &mut self,
        character_name: &str,
        width: u16,
        height: u16,
        depth: u8,
    ) -> Result<Picture> {
        let staging_picture = self.ensure_staging_pixmap(character_name, width, height, depth)?;
        let identity_transform = Transform {
            matrix11: to_fixed(1.0),
            matrix22: to_fixed(1.0),
            matrix33: to_fixed(1.0),
            ..Default::default()
        };
        self.conn
            .render_set_picture_transform(self.src_picture, identity_transform)
            .context(format!(
                "Failed to reset source transform before staging '{}'",
                character_name
            ))?;
        self.conn
            .render_composite(
                PictOp::SRC,
                self.src_picture,
                0u32,
                staging_picture,
                0,
                0,
                0,
                0,
                0,
                0,
                width,
                height,
            )
            .context(format!(
                "Failed to stage source window with inferior windows for '{}'",
                character_name
            ))?;
        Ok(staging_picture)
    }

    fn ensure_named_source_pixmap(
        &mut self,
        character_name: &str,
        width: u16,
        height: u16,
    ) -> Result<Picture> {
        if !self.source_pixmap_stale
            && let Some((_, picture, current_width, current_height, current_name)) =
                self.source_pixmap.as_ref()
            && *current_width == width
            && *current_height == height
            && current_name == character_name
        {
            return Ok(*picture);
        }

        if !self.composite_version_queried {
            self.conn
                .composite_query_version(0, 4)
                .context("Failed to query Composite extension version")?
                .reply()
                .context("Failed to read Composite extension version")?;
            self.composite_version_queried = true;
        }

        if !self.source_redirected {
            self.conn
                .composite_redirect_window(self.src, Redirect::AUTOMATIC)
                .context(format!(
                    "Failed to redirect source window for '{}'",
                    character_name
                ))?
                .check()
                .context(format!(
                    "Could not Composite-redirect source window for '{}'",
                    character_name
                ))?;
            self.source_redirected = true;
        }

        let pixmap = self
            .conn
            .generate_id()
            .context("Failed to generate named source pixmap ID")?;
        self.conn
            .composite_name_window_pixmap(self.src, pixmap)
            .context(format!(
                "Failed to name source window pixmap for '{}'",
                character_name
            ))?
            .check()
            .context(format!(
                "Source window for '{}' is not available as a Composite pixmap",
                character_name
            ))?;

        let picture = self
            .conn
            .generate_id()
            .context("Failed to generate named source picture ID")?;
        let create_picture = self
            .conn
            .render_create_picture(
                picture,
                pixmap,
                self.src_format,
                &CreatePictureAux::new().repeat(Repeat::PAD),
            )
            .context(format!(
                "Failed to create picture for named source pixmap '{}'",
                character_name
            ))?;
        if let Err(error) = create_picture.check() {
            if let Err(cleanup_error) = self.conn.free_pixmap(pixmap) {
                error!(pixmap, error = %cleanup_error, "Failed to free rejected source pixmap");
            }
            return Err(error).context(format!(
                "Failed to create picture for named source pixmap '{}'",
                character_name
            ));
        }

        let set_filter = self
            .conn
            .render_set_picture_filter(picture, self.render_filter.as_bytes(), &[])
            .context(format!(
                "Failed to set filter on named source picture for '{}'",
                character_name
            ))?;
        if let Err(error) = set_filter.check() {
            if let Err(cleanup_error) = self.conn.render_free_picture(picture) {
                error!(picture, error = %cleanup_error, "Failed to free rejected source picture");
            }
            if let Err(cleanup_error) = self.conn.free_pixmap(pixmap) {
                error!(pixmap, error = %cleanup_error, "Failed to free rejected source pixmap");
            }
            return Err(error).context(format!(
                "Failed to set filter on named source picture for '{}'",
                character_name
            ));
        }

        if let Some((previous_pixmap, previous_picture, _, _, _)) =
            self.source_pixmap
                .replace((pixmap, picture, width, height, character_name.to_string()))
        {
            if let Err(error) = self.conn.render_free_picture(previous_picture) {
                error!(
                    picture = previous_picture,
                    error = %error,
                    "Failed to free previous named source picture"
                );
            }
            if let Err(error) = self.conn.free_pixmap(previous_pixmap) {
                error!(
                    pixmap = previous_pixmap,
                    error = %error,
                    "Failed to free previous named source pixmap"
                );
            }
        }
        self.source_pixmap_stale = false;

        Ok(picture)
    }

    /// Diagnostic: sample a drawable strip and report how much of it is (near-)black.
    /// Used only when `EPM_DEBUG_PIXELS` is enabled (see `debug_capture`).
    fn probe_strip(&self, drawable: Window, label: &str, x: i16, y: i16, width: u16, height: u16) {
        let img = match self
            .conn
            .get_image(
                ImageFormat::Z_PIXMAP,
                drawable,
                x,
                y,
                width,
                height,
                u32::MAX,
            )
            .ok()
            .and_then(|c| c.reply().ok())
        {
            Some(img) => img,
            None => {
                warn!(drawable, %label, "EPM_DEBUG: strip probe failed");
                return;
            }
        };
        let data = img.data;
        let n = data.len() / 4;
        let mut black = 0usize;
        let mut near = 0usize;
        let mut max_ch = 0u8;
        for p in 0..n {
            let o = p * 4;
            let m = data[o].max(data[o + 1]).max(data[o + 2]);
            max_ch = max_ch.max(m);
            if m == 0 {
                black += 1;
            } else if m < 16 {
                near += 1;
            }
        }
        let total = n.max(1);
        let nonblack = n.saturating_sub(black).saturating_sub(near);
        info!(
            drawable,
            %label,
            x,
            y,
            width,
            height,
            pixels = n,
            black,
            near,
            nonblack,
            max_channel = max_ch,
            black_frac = format!("{:.3}", black as f64 / total as f64),
            "EPM_DEBUG: strip probe"
        );
    }

    /// Diagnostic: emit a compact bottom-to-top brightness profile of a 1px column so the
    /// exact height of any black band can be read directly (`B` = black row, `C` = content
    /// row). Used only when `EPM_DEBUG_PIXELS` is enabled.
    fn probe_profile(&self, drawable: Window, label: &str, x: i16, height: u16) {
        let win_h = match self
            .conn
            .get_geometry(drawable)
            .ok()
            .and_then(|c| c.reply().ok())
        {
            Some(g) => g.height as i16,
            None => return,
        };
        let y = win_h - height as i16;
        if y < 0 {
            return;
        }
        let img = match self
            .conn
            .get_image(ImageFormat::Z_PIXMAP, drawable, x, y, 1, height, u32::MAX)
            .ok()
            .and_then(|c| c.reply().ok())
        {
            Some(img) => img,
            None => {
                warn!(%label, "EPM_DEBUG: profile probe failed");
                return;
            }
        };
        let data = img.data;
        let n = data.len() / 4;
        let mut profile = String::with_capacity(n);
        let mut black_count = 0usize;
        for p in (0..n).rev() {
            let o = p * 4;
            let m = data[o].max(data[o + 1]).max(data[o + 2]);
            if m < 8 {
                profile.push('B');
                black_count += 1;
            } else {
                profile.push('C');
            }
        }
        info!(
            %label,
            x,
            height,
            black_px = black_count,
            profile = %profile,
            "EPM_DEBUG: bottom profile (bottom->top; B=black, C=content)"
        );
    }

    /// Diagnostic: log capture geometry + source child window tree, then pixel-probe the
    /// bottom strip of the source (EVE) window and the thumbnail. Gated by
    /// `EPM_DEBUG_PIXELS`. Localises the Cinnamon/mutter windowed black bar to the
    /// captured source vs the composited thumbnail.
    fn debug_capture(
        &self,
        character_name: &str,
        dimensions: Dimensions,
        src_width: u16,
        src_height: u16,
    ) {
        let enabled = std::env::var_os("EPM_DEBUG_PIXELS")
            .map(|v| {
                let s = v.to_string_lossy().to_lowercase();
                !(s.is_empty() || s == "0" || s == "false" || s == "no")
            })
            .unwrap_or(false);
        if !enabled {
            return;
        }

        let src_geom = self
            .conn
            .get_geometry(self.src)
            .ok()
            .and_then(|c| c.reply().ok());
        let src_geom = match src_geom {
            Some(g) => g,
            None => {
                warn!(%character_name, "EPM_DEBUG: src geometry failed");
                return;
            }
        };

        let mut child_info: Vec<(u32, i16, i16, u16, u16)> = Vec::new();
        if let Ok(cookie) = self.conn.query_tree(self.src)
            && let Ok(q) = cookie.reply()
        {
            for &w in &q.children {
                let geo = self.conn.get_geometry(w).ok().and_then(|c| c.reply().ok());
                if let Some(g) = geo {
                    child_info.push((w, g.x, g.y, g.width, g.height));
                }
            }
        }

        let scale_x = src_width as f64 / dimensions.width.max(1) as f64;
        let scale_y = src_height as f64 / dimensions.height.max(1) as f64;
        let session = std::env::var("XDG_SESSION_TYPE").unwrap_or_default();
        let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
        info!(
            %character_name,
            session = %session,
            desktop = %desktop,
            src = self.src,
            parent = ?self.parent,
            src_x = src_geom.x,
            src_y = src_geom.y,
            src_w = src_width,
            src_h = src_height,
            src_depth = src_geom.depth,
            dst_w = dimensions.width,
            dst_h = dimensions.height,
            scale_x,
            scale_y,
            child_count = child_info.len(),
            children = ?child_info,
            "EPM_DEBUG: capture geometry"
        );

        // Bottom strip of the source (EVE) window.
        let probe_h = src_height.clamp(1, 16);
        let src_y = (src_height as i16 - probe_h as i16).max(0);
        self.probe_strip(self.src, "src-bottom", 0, src_y, src_width, probe_h);

        if let Some((pixmap, _, width, height, _)) = self.source_pixmap {
            info!(pixmap, width, height, "EPM_DEBUG: named source pixmap");
            let pixmap_probe_h = height.clamp(1, 16);
            self.probe_strip(
                pixmap,
                "named-pixmap-bottom",
                0,
                (height - pixmap_probe_h) as i16,
                width,
                pixmap_probe_h,
            );
            let mid_y = (height / 2).saturating_sub(pixmap_probe_h / 2);
            self.probe_strip(
                pixmap,
                "named-pixmap-mid",
                0,
                mid_y as i16,
                width,
                pixmap_probe_h,
            );
        }

        // Bottom strip of the thumbnail (destination) window.
        let dprobe_h = dimensions.height.clamp(1, 16);
        let dsrc_y = (dimensions.height as i16 - dprobe_h as i16).max(0);
        self.probe_strip(
            self.window,
            "dst-bottom",
            0,
            dsrc_y,
            dimensions.width,
            dprobe_h,
        );

        // Mid strip of the thumbnail as a non-black reference.
        let mid_h = dimensions.height.clamp(1, 8);
        let mid_y = (dimensions.height / 2).saturating_sub(mid_h / 2);
        self.probe_strip(
            self.window,
            "dst-mid",
            0,
            mid_y as i16,
            dimensions.width,
            mid_h,
        );

        // Exact bottom-to-top brightness profile of the thumbnail, so the black band height
        // is unambiguous (B=black, C=content). Sampled at centre-x and one quarter-x.
        let cw = dimensions.width.max(1) as i16;
        self.probe_profile(self.window, "dst-profile-center", cw / 2, 64);
        self.probe_profile(self.window, "dst-profile-q1", cw / 4, 64);

        // Window vs configured size check: if the thumbnail window were larger than the
        // configured dimensions, the composite would only cover a sub-region and leave a
        // black band. Diagnosis confirmed window == configured (no mismatch), so the band
        // was a transform/sampling issue (fixed by the dst/src scale set in capture()).
        if let Some(wg) = self
            .conn
            .get_geometry(self.window)
            .ok()
            .and_then(|c| c.reply().ok())
        {
            info!(
                %character_name,
                window_w = wg.width,
                window_h = wg.height,
                configured_w = dimensions.width,
                configured_h = dimensions.height,
                src_w = src_width,
                src_h = src_height,
                "EPM_DEBUG: window vs configured vs source size"
            );
        }
    }

    /// Fills the thumbnail with a static solid color.
    pub fn fill_static(
        &self,
        character_name: &str,
        dimensions: Dimensions,
        color: x11rb::protocol::render::Color,
    ) -> Result<()> {
        let rect = x11rb::protocol::xproto::Rectangle {
            x: 0,
            y: 0,
            width: dimensions.width,
            height: dimensions.height,
        };

        self.conn
            .render_fill_rectangles(PictOp::SRC, self.dst_picture, color, &[rect])
            .with_context(|| format!("Failed to fill static color for '{}'", character_name))?;
        Ok(())
    }

    /// Draws the border and updates the name overlay.
    ///
    /// # Arguments
    /// * `focused` - Selects the configured active or inactive border style.
    /// * `skipped` - If true, draws the skipped indicator (diagonal red lines).
    pub fn border(
        &self,
        display_config: &DisplayConfig,
        identity: OverlayIdentity<'_>,
        dimensions: Dimensions,
        focused: bool,
        skipped: bool,
        font_renderer: &FontRenderer,
    ) -> Result<()> {
        self.overlay.draw_border(
            display_config,
            identity,
            dimensions,
            focused,
            skipped,
            font_renderer,
        )
    }

    /// Renders the "MINIMIZED" state overlay.
    ///
    /// Clears any existing border and draws the localized logic for minimized windows.
    pub fn minimized(
        &self,
        display_config: &DisplayConfig,
        identity: OverlayIdentity<'_>,
        dimensions: Dimensions,
        font_renderer: &FontRenderer,
    ) -> Result<()> {
        self.overlay
            .draw_minimized(display_config, identity, dimensions, font_renderer)?;

        // Explicitly clear background to black using fill_static.
        // We cannot use self.update() here because it calls capture(), which correctly skips
        // unmapped windows to prevent KWin crashes. However, for the minimized state,
        // we WANT to clear the old content (frozen image).
        let black = x11rb::protocol::render::Color {
            red: 0,
            green: 0,
            blue: 0,
            alpha: 0xffff,
        };
        self.fill_static(identity.style, dimensions, black)?;

        self.overlay(identity.style, dimensions).context(format!(
            "Failed to update minimized display for '{}'",
            identity.style
        ))?;
        Ok(())
    }

    /// Updates the preview's window title; overlay text is rebuilt with the border.
    pub fn set_display_name(&self, name: &str) -> Result<()> {
        Self::set_window_title(self.conn, self.atoms, self.window, name)
    }

    /// Composites the text/border overlay on top of the thumbnail content.
    pub fn overlay(&self, character_name: &str, dimensions: Dimensions) -> Result<()> {
        self.conn
            .render_composite(
                PictOp::OVER,
                self.overlay.overlay_picture,
                0u32,
                self.dst_picture,
                0,
                0,
                0,
                0,
                0,
                0,
                dimensions.width,
                dimensions.height,
            )
            .with_context(|| {
                format!(
                    "Failed to composite overlay onto destination for '{}'",
                    character_name
                )
            })?;
        Ok(())
    }

    /// Logic for full update cycle: capture source -> apply overlay.
    ///
    /// Returns `Ok(true)` when the redraw completed, or `Ok(false)` when the
    /// capture was skipped (source still rendering or unmapped). In the skip
    /// case the thumbnail keeps its current content and the overlay is not
    /// re-drawn, preserving the existing border/text state.
    pub fn update(&mut self, character_name: &str, dimensions: Dimensions) -> Result<bool> {
        if !self.capture(character_name, dimensions).context(format!(
            "Failed to capture source window for '{}'",
            character_name
        ))? {
            return Ok(false);
        }
        self.overlay(character_name, dimensions)
            .context(format!("Failed to apply overlay for '{}'", character_name))?;
        Ok(true)
    }

    /// Logic for static update cycle: fill static color -> apply overlay.
    pub fn update_static(
        &self,
        character_name: &str,
        dimensions: Dimensions,
        color: x11rb::protocol::render::Color,
    ) -> Result<()> {
        self.fill_static(character_name, dimensions, color)?;
        self.overlay(character_name, dimensions)
            .with_context(|| format!("Failed to apply overlay for '{}'", character_name))?;
        Ok(())
    }

    /// Moves the thumbnail window to a new position.
    pub fn reposition(&mut self, x: i16, y: i16) -> Result<()> {
        self.queue_reposition(x, y)?;

        self.conn
            .flush()
            .context("Failed to flush X11 connection after reposition")?;
        Ok(())
    }

    /// Queues a thumbnail move without flushing the X11 connection.
    pub(super) fn queue_reposition(&self, x: i16, y: i16) -> Result<()> {
        self.conn
            .configure_window(
                self.window,
                &ConfigureWindowAux::new().x(x as i32).y(y as i32),
            )
            .with_context(|| {
                format!(
                    "Failed to reposition thumbnail window {} to ({}, {})",
                    self.window, x, y
                )
            })?;
        Ok(())
    }

    /// Resizes the thumbnail window and recreates necessary render resources.
    pub fn resize(&mut self, character_name: &str, width: u16, height: u16) -> Result<()> {
        self.conn
            .configure_window(
                self.window,
                &ConfigureWindowAux::new()
                    .width(width as u32)
                    .height(height as u32),
            )
            .context(format!("Failed to resize window for '{}'", character_name))?;

        // Recreate overlay resources via helper
        self.overlay
            .resize(self.root, width, height)
            .context(format!(
                "Failed to resize overlay resources for '{}'",
                character_name
            ))?;

        self.conn
            .flush()
            .context("Failed to flush X11 connection after resize")?;
        Ok(())
    }
}

impl Drop for ThumbnailRenderer<'_> {
    fn drop(&mut self) {
        // Clean up each resource independently to prevent cascade failures
        // If one cleanup fails, we still attempt to clean up the rest

        if let Err(e) = self.conn.damage_destroy(self.damage) {
            error!(damage = self.damage, error = %e, "Failed to destroy damage");
        }
        if let Some(output_damage) = self.output_damage
            && let Err(e) = self.conn.damage_destroy(output_damage)
        {
            error!(
                damage = output_damage,
                error = %e,
                "Failed to destroy output damage"
            );
        }

        // OverlayRenderer Drop will handle overlay resources

        if let Err(e) = self.conn.render_free_picture(self.src_picture) {
            error!(
                picture = self.src_picture,
                error = %e,
                "Failed to free source picture"
            );
        }

        if let Some((pixmap, picture, _, _)) = self.staging_pixmap {
            if let Err(e) = self.conn.render_free_picture(picture) {
                error!(picture, error = %e, "Failed to free staging picture");
            }
            if let Err(e) = self.conn.free_pixmap(pixmap) {
                error!(pixmap, error = %e, "Failed to free staging pixmap");
            }
        }

        if let Some((pixmap, picture, _, _, _)) = self.source_pixmap {
            if let Err(e) = self.conn.render_free_picture(picture) {
                error!(picture, error = %e, "Failed to free named source picture");
            }
            if let Err(e) = self.conn.free_pixmap(pixmap) {
                error!(pixmap, error = %e, "Failed to free named source pixmap");
            }
        }

        if self.source_redirected
            && let Err(e) = self
                .conn
                .composite_unredirect_window(self.src, Redirect::AUTOMATIC)
        {
            error!(window = self.src, error = %e, "Failed to unredirect source window");
        }

        if let Err(e) = self.conn.render_free_picture(self.dst_picture) {
            error!(
                picture = self.dst_picture,
                error = %e,
                "Failed to free destination picture"
            );
        }

        if let Err(e) = self.conn.destroy_window(self.window) {
            error!(
                window = self.window,
                error = %e,
                "Failed to destroy window"
            );
        }

        if let Err(e) = self.conn.flush() {
            error!(error = %e, "Failed to flush X11 connection during cleanup");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{RenderSource, default_render_source, resolve_render_source};

    #[test]
    fn pixmap_setting_defaults_to_staged_capture() {
        assert_eq!(default_render_source(true), RenderSource::StagedPixmap);
        assert_eq!(default_render_source(false), RenderSource::Window);
    }

    #[test]
    fn staged_pixmap_source_can_be_limited_to_one_window() {
        assert_eq!(
            resolve_render_source("staged-pixmap:155189249", 155189249).unwrap(),
            RenderSource::StagedPixmap
        );
        assert_eq!(
            resolve_render_source("staged-pixmap:155189249", 163577857).unwrap(),
            RenderSource::Window
        );
    }

    #[test]
    fn staged_pixmap_source_without_target_selects_all_windows() {
        assert_eq!(
            resolve_render_source("staged-pixmap", 155189249).unwrap(),
            RenderSource::StagedPixmap
        );
    }

    #[test]
    fn staged_pixmap_source_rejects_non_numeric_target() {
        assert!(resolve_render_source("staged-pixmap:invalid", 155189249).is_err());
    }
}
