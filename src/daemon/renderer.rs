//! Daemon Thumbnail Renderer
//!
//! Handles low-level X11 window creation, rendering, and resource management.

use anyhow::{Context, Result};
use tracing::{debug, error, info, warn};
use x11rb::connection::Connection;
use x11rb::cookie::Cookie;
use x11rb::errors::{ConnectionError, ReplyError};
use x11rb::protocol::ErrorKind;
use x11rb::protocol::damage::{
    ConnectionExt as DamageExt, Damage, ReportLevel as DamageReportLevel,
};
use x11rb::protocol::render::{
    ConnectionExt as RenderExt, CreatePictureAux, PictOp, Picture, Transform,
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

/// Most parent links followed when looking for the window to read a source through.
const MAX_ANCESTRY_DEPTH: usize = 16;

/// Where a source window sits in the window tree, and the window its preview reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SourceAncestry {
    /// The immediate parent, or `None` when the source is a child of root.
    parent: Option<Window>,
    /// The window the source picture reads; see [`query_ancestry`].
    capture: Window,
    /// The depth of `capture`, which picks the source picture format.
    capture_depth: u8,
}

/// Finds the window that owns the pixmap the source draws into.
///
/// A window with the same depth as its parent normally has no pixmap of its own. It draws into
/// the parent's pixmap at its offset, as a client does inside a same-depth WM frame (muffin,
/// KWin X11). Some X servers (glamor) apply that offset before a scale transform, so reading
/// the client shifts the preview by offset × (scale − 1). The walk climbs while depths match
/// and stops at a child of root, which a compositor redirects into a pixmap at (0, 0), or at a
/// window whose depth differs from its parent's. The X server redirects such a window into its
/// own pixmap (a 24-bit client in a 32-bit frame), so it is read directly.
///
/// Equal depth is a heuristic for a shared pixmap, not a guarantee: a client that a compositor
/// redirects on its own (manual redirection below the top level) has its own pixmap at the
/// same depth, and reading the frame then shows the frame instead. No supported setup is known
/// to do that.
///
/// A failed query or a chain deeper than [`MAX_ANCESTRY_DEPTH`] reads the source directly.
fn query_ancestry(conn: &RustConnection, src: Window, src_depth: u8) -> SourceAncestry {
    let mut parent = None;
    let walk = (|| -> Result<Option<(Window, u8)>, ReplyError> {
        let (mut window, mut depth) = (src, src_depth);
        for _ in 0..MAX_ANCESTRY_DEPTH {
            let tree = conn.query_tree(window)?.reply()?;
            if tree.parent == tree.root {
                return Ok(Some((window, depth)));
            }
            if window == src {
                parent = Some(tree.parent);
            }
            let parent_depth = conn.get_geometry(tree.parent)?.reply()?.depth;
            if parent_depth != depth {
                return Ok(Some((window, depth)));
            }
            (window, depth) = (tree.parent, parent_depth);
        }
        Ok(None)
    })();
    let (capture, capture_depth) = match walk {
        Ok(Some(found)) => found,
        Ok(None) => {
            warn!(
                window = src,
                "Window tree is deeper than {MAX_ANCESTRY_DEPTH} levels; reading the source window directly"
            );
            (src, src_depth)
        }
        Err(error) => {
            warn!(window = src, error = %error, "Failed to query the source's ancestors; reading the source window directly");
            (src, src_depth)
        }
    };
    SourceAncestry {
        parent,
        capture,
        capture_depth,
    }
}

/// Replies about the window the source is read through, pipelined with the source's own.
struct CaptureWindowCookies<'c> {
    offset: Cookie<'c, RustConnection, TranslateCoordinatesReply>,
    attrs: Cookie<'c, RustConnection, GetWindowAttributesReply>,
    geometry: Cookie<'c, RustConnection, GetGeometryReply>,
}

impl CaptureWindowCookies<'_> {
    fn discard(self) {
        self.offset.discard_reply_and_errors();
        self.attrs.discard_reply_and_errors();
        self.geometry.discard_reply_and_errors();
    }

    /// Returns the source's offset inside `window`, or `None` when `window` cannot be read.
    ///
    /// After a WM unframes the source, the old frame can be unmapped or destroyed before the
    /// ReparentNotify that rebinds the preview is read. So `window` gets its own checks:
    ///
    /// - Unmapped: skipped, for the same reason as the source's map-state guard.
    /// - Destroyed: a `BadWindow` or `BadDrawable` naming `window` is not the source's own
    ///   destruction, so it skips instead of failing.
    /// - 1 px wide or high: skipped. Such a frame can hold a viewable source, so the source's
    ///   size guard does not cover it.
    ///
    /// A stale frame that is still mapped is read until the rebind, which can show the frame's
    /// own content for a moment.
    fn readable_offset(self, window: Window) -> Result<Option<(i16, i16)>, ReplyError> {
        let missing = |error: ReplyError| match &error {
            ReplyError::X11Error(x11_error)
                if matches!(
                    x11_error.error_kind,
                    ErrorKind::Window | ErrorKind::Drawable
                ) && x11_error.bad_value == window =>
            {
                Ok(None)
            }
            _ => Err(error),
        };
        // Take every reply before deciding, so none is left to report an error later.
        let (offset, attrs, geometry) = (
            self.offset.reply(),
            self.attrs.reply(),
            self.geometry.reply(),
        );
        let offset = match offset {
            Ok(offset) => offset,
            Err(error) => return missing(error),
        };
        let attrs = match attrs {
            Ok(attrs) => attrs,
            Err(error) => return missing(error),
        };
        let geometry = match geometry {
            Ok(geometry) => geometry,
            Err(error) => return missing(error),
        };
        if attrs.map_state != MapState::VIEWABLE || geometry.width <= 1 || geometry.height <= 1 {
            return Ok(None);
        }
        Ok(Some((offset.dst_x, offset.dst_y)))
    }
}

/// Maps destination pixel `(u, v)` to source point `(sx·u + dx, sy·v + dy)` in 16.16 fixed point.
///
/// `(dx, dy)` is the source's offset inside the picture's window. It lives in the matrix,
/// which Render applies in source space, so it is correct whether or not the server applies
/// a window's offset inside its backing pixmap before the scale.
fn source_transform(src_w: u16, src_h: u16, dx: i16, dy: i16, dst: Dimensions) -> Transform {
    Transform {
        matrix11: to_fixed(f32::from(src_w) / f32::from(dst.width)),
        matrix13: to_fixed(f32::from(dx)),
        matrix22: to_fixed(f32::from(src_h) / f32::from(dst.height)),
        matrix23: to_fixed(f32::from(dy)),
        matrix33: to_fixed(1.0),
        ..Default::default()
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
    root: Window,
    /// The source's depth, kept for walking its ancestors again after a reparent.
    src_depth: u8,
    /// The window the source picture reads: the source itself when it has its own pixmap,
    /// otherwise the same-depth ancestor whose pixmap it draws into (normally the WM frame).
    /// The source's offset inside it goes into the transform; see [`query_ancestry`].
    pub capture_window: Window,

    // === X11 Render Resources (private, owned resources) ===
    src_picture: Picture,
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

    /// Rebuilds the source picture after the source was reparented.
    ///
    /// A window manager frames a client, unframes it on exit, or swaps its frame; each sends
    /// the source a ReparentNotify. The picture is rebuilt even when the window it reads keeps
    /// its ID: a WM can destroy a frame and create one with the same ID before this event is
    /// read, and the old picture died with the old frame. A WM that later reparents the frame
    /// itself sends the source nothing, so the old binding stays until the next reparent.
    pub fn rebind_source(&mut self, ctx: &AppContext, character_name: &str) -> Result<()> {
        let ancestry = query_ancestry(self.conn, self.src, self.src_depth);
        let (picture, capture_window) =
            Self::bind_source_picture(ctx, self.src, self.src_depth, ancestry, character_name)?;
        let old_picture = std::mem::replace(&mut self.src_picture, picture);
        let old_capture_window = std::mem::replace(&mut self.capture_window, capture_window);
        // Destroying a window frees its pictures, so the old frame may have taken this one
        // with it. Ignore the BadPicture that freeing it again would report.
        self.conn
            .render_free_picture(old_picture)
            .with_context(|| format!("Failed to free old source picture for '{character_name}'"))?
            .ignore_error();
        info!(
            character = %character_name,
            window = self.src,
            old_capture_window,
            capture_window,
            "Rebound preview after the source was reparented"
        );
        Ok(())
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

    /// Creates the picture that reads `src` through `capture`, checking that the server made it.
    fn create_source_picture(
        ctx: &AppContext,
        src: Window,
        capture: Window,
        capture_depth: u8,
        character_name: &str,
    ) -> Result<Picture> {
        // Determine source format based on the depth of the window read
        let src_format = if capture_depth == 32 {
            info!(character = %character_name, depth = capture_depth, format = "ARGB32", "Using ARGB format for source window");
            ctx.formats.argb
        } else {
            // Default to RGB (usually 24-bit)
            // If it's not 32 or root depth, this might still be wrong, but it covers standard cases.
            debug!(character = %character_name, depth = capture_depth, format = "RGB24", "Using RGB format for source window");
            ctx.formats.rgb
        };

        let src_picture = ctx
            .conn
            .generate_id()
            .context("Failed to generate ID for source picture")?;

        // Reading through an ancestor must include the source and its children. Reading the
        // source itself uses the default mode, which already includes its own content.
        let aux = if capture == src {
            CreatePictureAux::new()
        } else {
            CreatePictureAux::new().subwindowmode(SubwindowMode::INCLUDE_INFERIORS)
        };
        ctx.conn
            .render_create_picture(src_picture, capture, src_format, &aux)
            .map_err(ReplyError::from)
            .and_then(|cookie| cookie.check())
            .with_context(|| format!("Failed to create source picture for '{character_name}'"))?;

        // Apply bilinear filter for smoother downscaling (better text readability)
        if let Err(error) = ctx
            .conn
            .render_set_picture_filter(src_picture, "bilinear".as_bytes(), &[])
            .map_err(ReplyError::from)
            .and_then(|cookie| cookie.check())
        {
            // Best effort: if the window died, the server already freed the picture with it.
            if let Ok(cookie) = ctx.conn.render_free_picture(src_picture) {
                cookie.ignore_error();
            }
            return Err(error)
                .with_context(|| format!("Failed to set bilinear filter for '{character_name}'"));
        }

        Ok(src_picture)
    }

    /// Creates the source picture for `ancestry`, reading the source directly when the window
    /// found by the walk vanished before the picture was made. Returns the window it reads.
    fn bind_source_picture(
        ctx: &AppContext,
        src: Window,
        src_depth: u8,
        ancestry: SourceAncestry,
        character_name: &str,
    ) -> Result<(Picture, Window)> {
        match Self::create_source_picture(
            ctx,
            src,
            ancestry.capture,
            ancestry.capture_depth,
            character_name,
        ) {
            Ok(picture) => Ok((picture, ancestry.capture)),
            Err(error) if ancestry.capture != src => {
                warn!(character = %character_name, window = src, capture_window = ancestry.capture, error = ?error, "Failed to read the source through its frame; reading the source window directly");
                let picture =
                    Self::create_source_picture(ctx, src, src, src_depth, character_name)?;
                Ok((picture, src))
            }
            Err(error) => Err(error),
        }
    }

    /// Create the picture the preview is drawn into
    fn create_destination_picture(
        ctx: &AppContext,
        window: Window,
        character_name: &str,
    ) -> Result<Picture> {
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
        Ok(dst_picture)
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
        ctx.conn
            .damage_create(damage, src, DamageReportLevel::NON_EMPTY)
            .context(format!(
                "Failed to create damage tracking for '{}' (check DAMAGE extension)",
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

        // Find the existing parent and the window to read (handles already-running windowed clients)
        let ancestry = query_ancestry(ctx.conn, src, src_depth);
        if let Some(parent) = ancestry.parent {
            info!(
                window = src,
                parent,
                capture_window = ancestry.capture,
                "Detected existing parent for window"
            );
        }

        // Create rendering resources
        let (src_picture, capture_window) =
            Self::bind_source_picture(ctx, src, src_depth, ancestry, character_name)?;
        let dst_picture = Self::create_destination_picture(ctx, window, character_name)?;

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

        let renderer = Self {
            // X11 Window Handles
            window,
            src,
            parent: ancestry.parent,
            damage,
            root: ctx.screen.root,
            src_depth,
            capture_window,

            // X11 Render Resources
            src_picture,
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

    /// Sends the per-frame queries about the window the source is read through.
    fn capture_window_cookies(&self) -> Result<CaptureWindowCookies<'a>, ConnectionError> {
        let offset = self
            .conn
            .translate_coordinates(self.src, self.capture_window, 0, 0)?;
        let attrs = match self.conn.get_window_attributes(self.capture_window) {
            Ok(attrs) => attrs,
            Err(error) => {
                offset.discard_reply_and_errors();
                return Err(error);
            }
        };
        match self.conn.get_geometry(self.capture_window) {
            Ok(geometry) => Ok(CaptureWindowCookies {
                offset,
                attrs,
                geometry,
            }),
            Err(error) => {
                offset.discard_reply_and_errors();
                attrs.discard_reply_and_errors();
                Err(error)
            }
        }
    }

    /// Captures the current content of the source window and composites it into the thumbnail.
    ///
    /// This applies the necessary scaling transform to fit the source content into the thumbnail dimensions.
    /// Returns whether a source composite was queued; false preserves the safety skip.
    ///
    /// # Errors
    /// Returns an error if X11 composite operations fail.
    pub fn capture(&self, character_name: &str, dimensions: Dimensions) -> Result<bool> {
        // Pipeline the fresh queries instead of waiting before sending the next.
        let attr_cookie = self.conn.get_window_attributes(self.src)?;
        let geom_cookie = match self.conn.get_geometry(self.src) {
            Ok(cookie) => cookie,
            Err(error) => {
                attr_cookie.discard_reply_and_errors();
                return Err(error.into());
            }
        };
        // The window read through is asked about every frame too: the source's offset inside
        // it moves with the frame's decorations, and it can go stale before a rebind.
        let through_cookies = if self.capture_window == self.src {
            None
        } else {
            match self.capture_window_cookies() {
                Ok(cookies) => Some(cookies),
                Err(error) => {
                    attr_cookie.discard_reply_and_errors();
                    geom_cookie.discard_reply_and_errors();
                    return Err(error.into());
                }
            }
        };
        let attrs = match attr_cookie.reply() {
            Ok(attrs) => attrs,
            Err(error) => {
                geom_cookie.discard_reply_and_errors();
                if let Some(cookies) = through_cookies {
                    cookies.discard();
                }
                return Err(error.into());
            }
        };

        // SAFETY: Check map state to prevent crashing KWin/Xwayland.
        // Attempting to composite from an unmapped window (even with valid size)
        // triggers a "Double free or corruption" crash in glamor/Xwayland.
        if attrs.map_state != MapState::VIEWABLE {
            geom_cookie.discard_reply_and_errors();
            if let Some(cookies) = through_cookies {
                cookies.discard();
            }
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
        let geom = match geom_cookie.reply() {
            Ok(geom) => geom,
            Err(error) => {
                if let Some(cookies) = through_cookies {
                    cookies.discard();
                }
                return Err(error.into());
            }
        };
        let (offset_x, offset_y) = match through_cookies {
            None => (0, 0),
            Some(cookies) => match cookies.readable_offset(self.capture_window)? {
                Some(offset) => offset,
                None => {
                    debug!(
                        character = character_name,
                        src_window = self.src,
                        capture_window = self.capture_window,
                        "Skipping capture through an unreadable frame until the rebind"
                    );
                    return Ok(false);
                }
            },
        };
        let src_width = geom.width;
        let src_height = geom.height;

        // Debug logging for capture issues
        tracing::trace!(
            character = character_name,
            src_window = self.src,
            width = src_width,
            height = src_height,
            offset_x,
            offset_y,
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

        // The source origin stays (0, 0) in the composite; the offset is only in the matrix.
        let transform = source_transform(src_width, src_height, offset_x, offset_y, dimensions);
        self.conn
            .render_set_picture_transform(self.src_picture, transform)
            .with_context(|| format!("Failed to set transform for '{}'", character_name))?;
        self.conn
            .render_composite(
                PictOp::SRC,
                self.src_picture,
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
                format!("Failed to composite source window for '{}'", character_name)
            })?;
        Ok(true)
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
    pub fn update(&self, character_name: &str, dimensions: Dimensions) -> Result<()> {
        self.capture(character_name, dimensions)
            .with_context(|| format!("Failed to capture source window for '{}'", character_name))?;
        self.overlay(character_name, dimensions)
            .with_context(|| format!("Failed to apply overlay for '{}'", character_name))?;
        Ok(())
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

        // OverlayRenderer Drop will handle overlay resources

        if let Err(e) = self.conn.render_free_picture(self.src_picture) {
            error!(
                picture = self.src_picture,
                error = %e,
                "Failed to free source picture"
            );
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
    use super::*;
    use crate::x11::{CachedAtoms, CachedFormats};
    use x11rb::protocol::Event;

    const ONE: i32 = 1 << 16;

    /// Row-major entries; `Transform` has no `PartialEq` without x11rb's extra-traits feature.
    fn entries(t: &Transform) -> [i32; 9] {
        [
            t.matrix11, t.matrix12, t.matrix13, t.matrix21, t.matrix22, t.matrix23, t.matrix31,
            t.matrix32, t.matrix33,
        ]
    }

    #[test]
    fn source_transform_identity() {
        let transform = source_transform(250, 140, 0, 0, Dimensions::new(250, 140));
        assert_eq!(entries(&transform), [ONE, 0, 0, 0, ONE, 0, 0, 0, ONE]);
    }

    #[test]
    fn source_transform_scales_each_axis() {
        let transform = source_transform(1920, 1008, 0, 0, Dimensions::new(250, 140));
        let (sx, sy) = (to_fixed(7.68), to_fixed(7.2));
        assert_eq!(entries(&transform), [sx, 0, 0, 0, sy, 0, 0, 0, ONE]);
    }

    #[test]
    fn source_transform_translates_by_the_offset_in_source_space() {
        let transform = source_transform(1920, 1008, 4, 32, Dimensions::new(500, 280));
        let (sx, sy) = (to_fixed(3.84), to_fixed(3.6));
        assert_eq!(
            entries(&transform),
            [sx, 0, 4 * ONE, 0, sy, 32 * ONE, 0, 0, ONE]
        );

        let negative = source_transform(100, 100, -3, -7, Dimensions::new(100, 100));
        assert_eq!(
            entries(&negative),
            [ONE, 0, -3 * ONE, 0, ONE, -7 * ONE, 0, 0, ONE]
        );
    }

    #[test]
    #[ignore = "requires isolated Xvfb and EPM_X11_TESTS=1"]
    fn binding_falls_back_to_the_source_when_the_frame_is_gone() {
        assert_eq!(
            std::env::var("EPM_X11_TESTS").as_deref(),
            Ok("1"),
            "run display tests with EPM_X11_TESTS=1 under an isolated Xvfb server"
        );
        let (conn, screen_number) = x11rb::connect(None).unwrap();
        let screen = &conn.setup().roots[screen_number];
        let atoms = CachedAtoms::new(&conn).unwrap();
        let formats = CachedFormats::new(&conn, screen).unwrap();
        let ctx = AppContext {
            conn: &conn,
            screen,
            atoms: &atoms,
            formats: &formats,
        };
        let window = || {
            let window = conn.generate_id().unwrap();
            conn.create_window(
                screen.root_depth,
                window,
                screen.root,
                0,
                0,
                100,
                100,
                0,
                WindowClass::INPUT_OUTPUT,
                screen.root_visual,
                &CreateWindowAux::new(),
            )
            .unwrap()
            .check()
            .unwrap();
            window
        };
        let assert_no_async_errors = || {
            conn.get_input_focus().unwrap().reply().unwrap();
            while let Some(event) = conn.poll_for_event().unwrap() {
                assert!(!matches!(event, Event::Error(_)), "{event:?}");
            }
        };
        let (src, frame) = (window(), window());
        // The frame dies between the ancestry walk and the picture.
        conn.destroy_window(frame).unwrap().check().unwrap();
        let ancestry = SourceAncestry {
            parent: Some(frame),
            capture: frame,
            capture_depth: screen.root_depth,
        };
        let depth = screen.root_depth;
        let (picture, capture) =
            ThumbnailRenderer::bind_source_picture(&ctx, src, depth, ancestry, "test").unwrap();
        assert_eq!(capture, src);
        // The fallback picture is real, and the failed attempt left no async error behind.
        conn.render_free_picture(picture).unwrap().check().unwrap();
        assert_no_async_errors();

        // With the source gone as well, binding fails instead of returning a dead picture.
        conn.destroy_window(src).unwrap().check().unwrap();
        assert!(
            ThumbnailRenderer::bind_source_picture(&ctx, src, depth, ancestry, "test").is_err()
        );
        assert_no_async_errors();
    }
}
