//! Daemon Thumbnail Renderer
//!
//! Handles low-level X11 window creation, rendering, and resource management.

use std::cell::Cell;

use anyhow::{Context, Result};
use tracing::{debug, error, warn};
use x11rb::NONE;
use x11rb::connection::Connection;
use x11rb::cookie::Cookie;
use x11rb::errors::{ConnectionError, ReplyError};
use x11rb::protocol::ErrorKind;
use x11rb::protocol::damage::{
    ConnectionExt as DamageExt, Damage, ReportLevel as DamageReportLevel,
};
use x11rb::protocol::render::{
    Color, ConnectionExt as RenderExt, CreatePictureAux, PictOp, Pictformat, Picture, Transform,
};
use x11rb::protocol::xproto::*;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperExt;

use crate::common::color::{HexColor, Opacity};
use crate::common::constants::{PREVIEW_WINDOW_CLASS, x11};
use crate::common::types::{Dimensions, SourceKind};
use crate::x11::{
    AppContext, ArgbWindowVisual, PendingResources, free_picture, free_pixmap, to_fixed,
};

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

/// Fills a canvas with opaque black and waits for the server to confirm it.
fn clear_canvas(conn: &RustConnection, picture: Picture, dimensions: Dimensions) -> Result<()> {
    let black = Color {
        red: 0,
        green: 0,
        blue: 0,
        alpha: 0xffff,
    };
    let everything = Rectangle {
        x: 0,
        y: 0,
        width: dimensions.width,
        height: dimensions.height,
    };
    conn.render_fill_rectangles(PictOp::SRC, picture, black, &[everything])
        .map_err(ReplyError::from)
        .and_then(|cookie| cookie.check())
        .context("Failed to clear the preview canvas")
}

/// Creates an opaque canvas of `dimensions`, filled black.
///
/// A capture can be skipped (source unmapped or 1×1) right after the canvas is made, and the
/// frame is still finished and shown. Black keeps undefined pixels off the screen. Nothing is
/// left behind if any step fails.
fn create_canvas(
    conn: &RustConnection,
    root: Window,
    depth: u8,
    format: Pictformat,
    dimensions: Dimensions,
    character_name: &str,
) -> Result<(Pixmap, Picture)> {
    let mut pending = PendingResources::new(conn);
    let pixmap = conn
        .generate_id()
        .context("Failed to generate ID for preview canvas")?;
    conn.create_pixmap(depth, pixmap, root, dimensions.width, dimensions.height)
        .map_err(ReplyError::from)
        .and_then(|cookie| cookie.check())
        .with_context(|| format!("Failed to create preview canvas for '{character_name}'"))?;
    pending.pixmaps.push(pixmap);
    let picture = conn
        .generate_id()
        .context("Failed to generate ID for preview canvas picture")?;
    conn.render_create_picture(picture, pixmap, format, &CreatePictureAux::new())
        .map_err(ReplyError::from)
        .and_then(|cookie| cookie.check())
        .with_context(|| {
            format!("Failed to create preview canvas picture for '{character_name}'")
        })?;
    pending.pictures.push(picture);
    clear_canvas(conn, picture, dimensions).with_context(|| format!("for '{character_name}'"))?;
    pending.keep();
    Ok((pixmap, picture))
}

/// How finished frames reach the preview window.
///
/// KWin 6.8.4 ignores a window whose `_NET_WM_WINDOW_OPACITY` is below 1.0 when it decides
/// whether a fullscreen window can be scanned out directly, so such previews vanish over a
/// fullscreen EVE client (KDE bug 530138). A translucent preview therefore keeps window opacity
/// at 1.0 and carries its alpha in its pixels: every frame is drawn into an opaque canvas as
/// before, then copied into a depth-32 ARGB window through a solid alpha mask. Compositors treat
/// such pixels as premultiplied, which is what that copy produces.
#[derive(Debug)]
enum Presentation {
    /// An opaque preview, or one without an ARGB visual: frames are drawn into the window.
    Direct { window_picture: Picture },
    /// A translucent preview on an ARGB window.
    Masked(MaskedPresentation),
}

#[derive(Debug)]
struct MaskedPresentation {
    /// Root-depth pixmap holding the last finished frame, overlay included.
    canvas: Pixmap,
    canvas_picture: Picture,
    canvas_depth: u8,
    canvas_format: Pictformat,
    /// ARGB8888 picture of the preview window.
    window_picture: Picture,
    /// Solid fill at the configured opacity.
    alpha_mask: Picture,
    /// Whether a compositor blends the window. Without one the frame is copied opaque, since
    /// the server would show premultiplied pixels as they are (darker, not see-through).
    translucent: bool,
}

impl Presentation {
    /// The picture frames are drawn into.
    fn target(&self) -> Picture {
        match self {
            Self::Direct { window_picture } => *window_picture,
            Self::Masked(masked) => masked.canvas_picture,
        }
    }

    /// Creates the pictures for `window`. `argb` is `Some` when the window was made with it.
    fn create(
        ctx: &AppContext,
        window: Window,
        argb: Option<ArgbWindowVisual>,
        opacity: Opacity,
        dimensions: Dimensions,
        character_name: &str,
    ) -> Result<Self> {
        let Some(argb) = argb else {
            let window_picture = ctx
                .conn
                .generate_id()
                .context("Failed to generate ID for destination picture")?;
            ctx.conn
                .render_create_picture(
                    window_picture,
                    window,
                    ctx.formats.rgb,
                    &CreatePictureAux::new(),
                )
                .with_context(|| {
                    format!("Failed to create destination picture for '{character_name}'")
                })?;
            return Ok(Self::Direct { window_picture });
        };

        let (canvas, canvas_picture) = create_canvas(
            ctx.conn,
            ctx.screen.root,
            ctx.screen.root_depth,
            ctx.formats.rgb,
            dimensions,
            character_name,
        )?;
        // Built in steps; whatever exists is freed if a later step fails.
        let mut masked = MaskedPresentation {
            canvas,
            canvas_picture,
            canvas_depth: ctx.screen.root_depth,
            canvas_format: ctx.formats.rgb,
            window_picture: NONE,
            alpha_mask: NONE,
            translucent: ctx.compositor.is_active(),
        };
        let built = (|| -> Result<()> {
            let window_picture = ctx.conn.generate_id()?;
            ctx.conn
                .render_create_picture(
                    window_picture,
                    window,
                    argb.format,
                    &CreatePictureAux::new(),
                )
                .map_err(ReplyError::from)
                .and_then(|cookie| cookie.check())
                .context("Failed to create the ARGB window picture")?;
            masked.window_picture = window_picture;
            let alpha_mask = ctx.conn.generate_id()?;
            let alpha = Color {
                red: 0,
                green: 0,
                blue: 0,
                alpha: opacity.to_render_alpha(),
            };
            ctx.conn
                .render_create_solid_fill(alpha_mask, alpha)
                .map_err(ReplyError::from)
                .and_then(|cookie| cookie.check())
                .context("Failed to create the opacity mask")?;
            masked.alpha_mask = alpha_mask;
            Ok(())
        })();
        let presentation = Self::Masked(masked);
        if let Err(error) = built {
            presentation.release(ctx.conn);
            return Err(error).with_context(|| {
                format!("Failed to set up translucent presentation for '{character_name}'")
            });
        }
        Ok(presentation)
    }

    /// Copies the finished canvas into a translucent window; draws nothing for `Direct`.
    fn present(&self, conn: &RustConnection, dimensions: Dimensions) -> Result<()> {
        let Self::Masked(masked) = self else {
            return Ok(());
        };
        let mask = if masked.translucent {
            masked.alpha_mask
        } else {
            NONE
        };
        conn.render_composite(
            PictOp::SRC,
            masked.canvas_picture,
            mask,
            masked.window_picture,
            0,
            0,
            0,
            0,
            0,
            0,
            dimensions.width,
            dimensions.height,
        )
        .context("Failed to present the preview canvas")?;
        Ok(())
    }

    /// Frees every resource this presentation created. `NONE` entries were never made.
    fn release(&self, conn: &RustConnection) {
        match self {
            Self::Direct { window_picture } => free_picture(conn, *window_picture),
            Self::Masked(masked) => {
                for picture in [
                    masked.alpha_mask,
                    masked.window_picture,
                    masked.canvas_picture,
                ] {
                    if picture != NONE {
                        free_picture(conn, picture);
                    }
                }
                free_pixmap(conn, masked.canvas);
            }
        }
    }
}

/// Releases a presentation if renderer construction fails after it was made.
struct PresentationGuard<'c> {
    conn: &'c RustConnection,
    presentation: Option<Presentation>,
}

impl PresentationGuard<'_> {
    fn into_inner(mut self) -> Presentation {
        self.presentation
            .take()
            .expect("presentation is taken only once")
    }
}

impl Drop for PresentationGuard<'_> {
    fn drop(&mut self) {
        if let Some(presentation) = self.presentation.take() {
            presentation.release(self.conn);
        }
    }
}

#[derive(Debug)]
/// Handles low-level X11 window creation, rendering, and resource management.
///
/// This struct is responsible for:
/// - Creating and managing the X11 thumbnail window.
/// - Setting window properties (input masks, PID, and opacity only as a fallback).
/// - Compositing the source window and overlay, and presenting translucent frames.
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
    /// Where frames are drawn and how they reach the window; see [`Presentation`].
    presentation: Presentation,
    /// Whether the overlay changed since it was last composited onto a frame. A frame whose
    /// capture is skipped redraws the overlay only then, so translucent pixels do not build up.
    overlay_changed: Cell<bool>,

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
        debug!(
            character = %character_name,
            window = self.src,
            old_capture_window,
            capture_window,
            "Rebound preview after the source was reparented"
        );
        Ok(())
    }

    /// Creates the preview window: depth 32 with `argb`, otherwise at the root's depth.
    ///
    /// Returns the visual actually used. If the server refuses the ARGB window, the preview
    /// falls back to an opaque window and `None`, and opacity goes through the window property.
    fn create_window(
        ctx: &AppContext,
        character_name: &str,
        x: i16,
        y: i16,
        dimensions: Dimensions,
        argb: Option<ArgbWindowVisual>,
    ) -> Result<(Window, Option<ArgbWindowVisual>)> {
        let base = CreateWindowAux::new()
            .override_redirect(x11::OVERRIDE_REDIRECT)
            .event_mask(
                EventMask::SUBSTRUCTURE_NOTIFY
                    | EventMask::EXPOSURE
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE
                    | EventMask::POINTER_MOTION,
            );
        if let Some(argb) = argb {
            let window = ctx
                .conn
                .generate_id()
                .context("Failed to generate X11 window ID")?;
            // A visual other than the parent's needs its own colormap and border pixel, or the
            // server answers BadMatch. A transparent background covers the time before the
            // first frame.
            let created = ctx
                .conn
                .create_window(
                    x11::ARGB_DEPTH,
                    window,
                    ctx.screen.root,
                    x,
                    y,
                    dimensions.width,
                    dimensions.height,
                    0,
                    WindowClass::INPUT_OUTPUT,
                    argb.visual,
                    &base
                        .colormap(argb.colormap)
                        .border_pixel(0)
                        .background_pixel(0),
                )
                .map_err(ReplyError::from)
                .and_then(|cookie| cookie.check());
            match created {
                Ok(()) => return Ok((window, Some(argb))),
                Err(error) => warn!(
                    character = %character_name,
                    error = ?error,
                    "Failed to create an ARGB preview window; using an opaque window and the opacity property"
                ),
            }
        }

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
                &base,
            )
            .context(format!(
                "Failed to create thumbnail window for '{}'",
                character_name
            ))?;

        Ok((window, None))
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

    /// Setup window properties (title, WM_CLASS, always-on-top, PID, and opacity if needed)
    ///
    /// `net_wm_opacity` is set only for a translucent preview without an ARGB window. KWin 6.8.4
    /// hides such windows over a direct-scanout fullscreen window, so the pixel path is preferred.
    fn setup_window_properties(
        ctx: &AppContext,
        window: Window,
        net_wm_opacity: Option<u32>,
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

        if let Some(opacity) = net_wm_opacity {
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
        }

        // Set WM_CLASS
        ctx.conn
            .change_property8(
                PropMode::REPLACE,
                window,
                ctx.atoms.wm_class,
                AtomEnum::STRING,
                format!("{PREVIEW_WINDOW_CLASS}\0{PREVIEW_WINDOW_CLASS}\0").as_bytes(),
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
            debug!(character = %character_name, depth = capture_depth, format = "ARGB32", "Using ARGB format for source window");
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
        // Create window and setup properties. Translucent previews get an ARGB window when the
        // screen has one; see [`Presentation`].
        let opacity = display_config.opacity;
        let wanted_argb = if opacity.is_opaque() {
            None
        } else {
            ctx.formats.argb_window
        };
        let (window, argb) =
            Self::create_window(ctx, character_name, x, y, dimensions, wanted_argb)?;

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

        let net_wm_opacity =
            (!opacity.is_opaque() && argb.is_none()).then(|| opacity.to_net_wm_opacity());
        Self::setup_window_properties(
            ctx,
            window,
            net_wm_opacity,
            character_name,
            display_character_name,
        )?;

        // Find the existing parent and the window to read (handles already-running windowed clients)
        let ancestry = query_ancestry(ctx.conn, src, src_depth);
        if let Some(parent) = ancestry.parent {
            debug!(
                window = src,
                parent,
                capture_window = ancestry.capture,
                "Detected existing parent for window"
            );
        }

        // Create rendering resources
        let (src_picture, capture_window) =
            Self::bind_source_picture(ctx, src, src_depth, ancestry, character_name)?;
        // The picture belongs to the source (or its frame), not to the preview window, so it
        // outlives a failed construction unless freed here.
        let mut source_guard = PendingResources::new(ctx.conn);
        source_guard.pictures.push(src_picture);
        let presentation = PresentationGuard {
            conn: ctx.conn,
            presentation: Some(Presentation::create(
                ctx,
                window,
                argb,
                opacity,
                dimensions,
                character_name,
            )?),
        };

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
            presentation: presentation.into_inner(),
            // The overlay was just drawn and is not on any frame yet.
            overlay_changed: Cell::new(true),

            // Overlay
            overlay,

            // Borrowed Dependencies
            conn: ctx.conn,
            atoms: ctx.atoms,
        };

        // Success! Disable cleanup guards since Thumbnail's Drop will handle it now
        source_guard.keep();
        window_guard.should_cleanup = false;

        Ok(renderer)
    }

    /// Maps the thumbnail window, making it visible on screen.
    ///
    /// The X server can discard an unmapped window's contents, for example with no compositor
    /// and no backing store. A translucent preview presents again from its canvas, but a Direct
    /// window has no copy of its last frame. So after a map, the next full update draws the
    /// overlay again even if its capture is skipped, and the border and label come back.
    pub fn map(&self) -> Result<()> {
        self.conn.map_window(self.window)?.check()?;
        if matches!(self.presentation, Presentation::Direct { .. }) {
            self.overlay_changed.set(true);
        }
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
                self.presentation.target(),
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
        color: HexColor,
    ) -> Result<()> {
        let rect = x11rb::protocol::xproto::Rectangle {
            x: 0,
            y: 0,
            width: dimensions.width,
            height: dimensions.height,
        };

        self.conn
            .render_fill_rectangles(
                PictOp::SRC,
                self.presentation.target(),
                color.to_x11_color(),
                &[rect],
            )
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
        self.overlay_changed.set(true);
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
        background: HexColor,
        skipped: bool,
        font_renderer: &FontRenderer,
    ) -> Result<()> {
        self.overlay_changed.set(true);
        self.overlay.draw_minimized(
            display_config,
            identity,
            dimensions,
            skipped,
            font_renderer,
        )?;

        // Explicitly replace the background using fill_static.
        // We cannot use self.update() here because it calls capture(), which correctly skips
        // unmapped windows to prevent KWin crashes. However, for the minimized state,
        // we WANT to clear the old content (frozen image).
        self.fill_static(identity.style, dimensions, background)?;

        self.finish_frame(identity.style, dimensions)
            .context(format!(
                "Failed to update minimized display for '{}'",
                identity.style
            ))?;
        Ok(())
    }

    /// Updates the preview's window title; overlay text is rebuilt with the border.
    pub fn set_display_name(&self, name: &str) -> Result<()> {
        Self::set_window_title(self.conn, self.atoms, self.window, name)
    }

    /// Composites the text/border overlay onto the frame, then shows the finished frame.
    ///
    /// Every draw path ends here, so a translucent preview's window gets each finished frame.
    pub fn finish_frame(&self, character_name: &str, dimensions: Dimensions) -> Result<()> {
        self.conn
            .render_composite(
                PictOp::OVER,
                self.overlay.overlay_picture,
                0u32,
                self.presentation.target(),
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
        self.overlay_changed.set(false);
        self.presentation
            .present(self.conn, dimensions)
            .with_context(|| format!("Failed to present the frame for '{character_name}'"))
    }

    /// Shows the last finished frame again. A translucent preview presents its canvas; an
    /// opaque window already holds its frame and is left alone.
    pub fn show_last_frame(&self, dimensions: Dimensions) -> Result<()> {
        self.presentation.present(self.conn, dimensions)
    }

    /// Follows a compositor starting or stopping: a translucent preview shows its alpha only
    /// while one runs. A `visible` preview shows its last finished frame again, without a new
    /// capture or another overlay pass. A hidden one only records the state and uses it in its
    /// next repaint.
    pub fn set_compositing(
        &mut self,
        active: bool,
        dimensions: Dimensions,
        visible: bool,
    ) -> Result<()> {
        let Presentation::Masked(masked) = &mut self.presentation else {
            return Ok(());
        };
        if masked.translucent == active {
            return Ok(());
        }
        masked.translucent = active;
        if !visible {
            return Ok(());
        }
        self.presentation.present(self.conn, dimensions)
    }

    /// Logic for full update cycle: capture source -> apply overlay.
    ///
    /// A skipped capture (source unmapped or 1×1) leaves the last image in the frame. The
    /// overlay is drawn onto it again only if it changed, so a changed border or label still
    /// shows; drawing an unchanged overlay again would build up its translucent pixels. With
    /// nothing new to draw, the last finished frame is shown again.
    pub fn update(&self, character_name: &str, dimensions: Dimensions) -> Result<()> {
        let captured = self
            .capture(character_name, dimensions)
            .with_context(|| format!("Failed to capture source window for '{}'", character_name))?;
        if !captured && !self.overlay_changed.get() {
            return self.show_last_frame(dimensions);
        }
        self.finish_frame(character_name, dimensions)
            .with_context(|| format!("Failed to apply overlay for '{}'", character_name))?;
        Ok(())
    }

    /// Logic for static update cycle: fill static color -> apply overlay.
    pub fn update_static(
        &self,
        character_name: &str,
        dimensions: Dimensions,
        color: HexColor,
    ) -> Result<()> {
        self.fill_static(character_name, dimensions, color)?;
        self.finish_frame(character_name, dimensions)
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
    ///
    /// Every new resource is made, and the server has accepted the window size, before anything
    /// current is replaced. A failure leaves the preview as it was.
    pub fn resize(&mut self, character_name: &str, width: u16, height: u16) -> Result<()> {
        let dimensions = Dimensions::new(width, height);
        let mut pending = PendingResources::new(self.conn);
        let canvas = match &self.presentation {
            Presentation::Direct { .. } => None,
            Presentation::Masked(masked) => {
                let (pixmap, picture) = create_canvas(
                    self.conn,
                    self.root,
                    masked.canvas_depth,
                    masked.canvas_format,
                    dimensions,
                    character_name,
                )?;
                pending.pixmaps.push(pixmap);
                pending.pictures.push(picture);
                Some((pixmap, picture))
            }
        };
        let overlay = self
            .overlay
            .prepare_resize(self.root, width, height)
            .with_context(|| {
                format!("Failed to resize overlay resources for '{character_name}'")
            })?;
        pending.pixmaps.push(overlay.0);
        pending.pictures.push(overlay.1);
        self.conn
            .configure_window(
                self.window,
                &ConfigureWindowAux::new()
                    .width(u32::from(width))
                    .height(u32::from(height)),
            )
            .map_err(ReplyError::from)
            .and_then(|cookie| cookie.check())
            .with_context(|| format!("Failed to resize window for '{character_name}'"))?;

        // Nothing below can fail: install the new resources and free the old ones.
        pending.keep();
        if let (Some((pixmap, picture)), Presentation::Masked(masked)) =
            (canvas, &mut self.presentation)
        {
            let old_picture = std::mem::replace(&mut masked.canvas_picture, picture);
            let old_pixmap = std::mem::replace(&mut masked.canvas, pixmap);
            free_picture(self.conn, old_picture);
            free_pixmap(self.conn, old_pixmap);
        }
        self.overlay.commit_resize(overlay);
        self.overlay_changed.set(true);

        // The resize is committed, so the caller must record the new size whatever happens here.
        // The checked configure request already reached the server; this only sends the frees.
        if let Err(error) = self.conn.flush() {
            warn!(
                character = %character_name,
                error = %error,
                "Failed to flush X11 connection after resize"
            );
        }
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

        self.presentation.release(self.conn);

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
    fn clearing_a_canvas_overwrites_what_it_held() {
        assert_eq!(
            std::env::var("EPM_X11_TESTS").as_deref(),
            Ok("1"),
            "run display tests with EPM_X11_TESTS=1 under an isolated Xvfb server"
        );
        let (conn, screen_number) = x11rb::connect(None).unwrap();
        let screen = &conn.setup().roots[screen_number];
        let formats = CachedFormats::new(&conn, screen).unwrap();
        let dimensions = Dimensions::new(40, 30);
        let (pixmap, picture) = create_canvas(
            &conn,
            screen.root,
            screen.root_depth,
            formats.rgb,
            dimensions,
            "test",
        )
        .unwrap();
        // Xvfb hands out zeroed pixmaps, so paint this one red: only the clear can make it black.
        let red = Color {
            red: 0xffff,
            green: 0,
            blue: 0,
            alpha: 0xffff,
        };
        let everything = Rectangle {
            x: 0,
            y: 0,
            width: dimensions.width,
            height: dimensions.height,
        };
        conn.render_fill_rectangles(PictOp::SRC, picture, red, &[everything])
            .unwrap()
            .check()
            .unwrap();
        let pixels = |conn: &RustConnection| -> Vec<u32> {
            let image = conn
                .get_image(
                    ImageFormat::Z_PIXMAP,
                    pixmap,
                    0,
                    0,
                    dimensions.width,
                    dimensions.height,
                    u32::MAX,
                )
                .unwrap()
                .reply()
                .unwrap();
            let lsb = conn.setup().image_byte_order == ImageOrder::LSB_FIRST;
            image
                .data
                .as_chunks::<4>()
                .0
                .iter()
                .map(|&bytes| {
                    let pixel = if lsb {
                        u32::from_le_bytes(bytes)
                    } else {
                        u32::from_be_bytes(bytes)
                    };
                    pixel & 0xFFFFFF
                })
                .collect()
        };
        assert!(pixels(&conn).iter().all(|&pixel| pixel == 0xFF0000));
        clear_canvas(&conn, picture, dimensions).unwrap();
        assert!(pixels(&conn).iter().all(|&pixel| pixel == 0));
        free_picture(&conn, picture);
        free_pixmap(&conn, pixmap);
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
        let compositor = crate::x11::CompositorState::new(&conn, screen_number).unwrap();
        let ctx = AppContext {
            conn: &conn,
            screen,
            atoms: &atoms,
            formats: &formats,
            compositor: &compositor,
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
