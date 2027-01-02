//! Application context and cached X11 state

use anyhow::{Context, Result};
use tracing::{debug, warn};
use x11rb::connection::Connection;
use x11rb::errors::ReplyError;
use x11rb::protocol::render::{
    ConnectionExt as RenderExt, Fixed, PictType, Pictformat, Pictforminfo,
};
use x11rb::protocol::xproto::*;
use x11rb::rust_connection::RustConnection;

use super::CompositorState;

use crate::common::constants::{fixed_point, x11};

/// Application context holding immutable shared state
pub struct AppContext<'a> {
    pub conn: &'a RustConnection,
    pub screen: &'a Screen,
    pub atoms: &'a CachedAtoms,
    pub formats: &'a CachedFormats,
    /// Whether a compositor runs, which decides if translucent previews show their alpha.
    pub compositor: &'a CompositorState,
}

/// Pre-cached X11 atoms to avoid repeated roundtrips
#[derive(Debug)]
pub struct CachedAtoms {
    pub wm_name: Atom,
    pub utf8_string: Atom,
    pub net_wm_pid: Atom,
    pub net_wm_state: Atom,
    pub net_wm_state_hidden: Atom,
    pub net_wm_state_above: Atom,
    pub net_wm_window_opacity: Atom,
    pub wm_class: Atom,
    pub net_active_window: Atom,
    pub wm_change_state: Atom,
    pub wm_state: Atom,
    pub net_client_list: Atom,
    pub net_wm_window_type: Atom,
    pub net_wm_window_type_dock: Atom,
    pub net_wm_window_type_desktop: Atom,
    pub net_wm_window_type_toolbar: Atom,
    pub net_wm_window_type_menu: Atom,
    pub net_wm_window_type_utility: Atom,
    pub net_wm_window_type_splash: Atom,
    pub net_wm_window_type_dropdown_menu: Atom,
    pub net_wm_window_type_popup_menu: Atom,
    pub net_wm_window_type_tooltip: Atom,
    pub net_wm_window_type_notification: Atom,
    pub net_wm_window_type_combo: Atom,
    pub net_wm_window_type_dnd: Atom,
    pub net_wm_name: Atom,
    pub net_supporting_wm_check: Atom,
    pub net_wm_visible_name: Atom,
}

impl CachedAtoms {
    pub fn new(conn: &RustConnection) -> Result<Self> {
        Ok(Self {
            wm_name: conn
                .intern_atom(false, b"WM_NAME")
                .context("Failed to intern WM_NAME atom")?
                .reply()
                .context("Failed to get reply for WM_NAME atom")?
                .atom,
            utf8_string: conn
                .intern_atom(false, b"UTF8_STRING")
                .context("Failed to intern UTF8_STRING atom")?
                .reply()
                .context("Failed to get reply for UTF8_STRING atom")?
                .atom,
            net_wm_pid: conn
                .intern_atom(false, b"_NET_WM_PID")
                .context("Failed to intern _NET_WM_PID atom")?
                .reply()
                .context("Failed to get reply for _NET_WM_PID atom")?
                .atom,
            net_wm_state: conn
                .intern_atom(false, b"_NET_WM_STATE")
                .context("Failed to intern _NET_WM_STATE atom")?
                .reply()
                .context("Failed to get reply for _NET_WM_STATE atom")?
                .atom,
            net_wm_state_hidden: conn
                .intern_atom(false, b"_NET_WM_STATE_HIDDEN")
                .context("Failed to intern _NET_WM_STATE_HIDDEN atom")?
                .reply()
                .context("Failed to get reply for _NET_WM_STATE_HIDDEN atom")?
                .atom,
            net_wm_state_above: conn
                .intern_atom(false, b"_NET_WM_STATE_ABOVE")
                .context("Failed to intern _NET_WM_STATE_ABOVE atom")?
                .reply()
                .context("Failed to get reply for _NET_WM_STATE_ABOVE atom")?
                .atom,
            net_wm_window_opacity: conn
                .intern_atom(false, b"_NET_WM_WINDOW_OPACITY")
                .context("Failed to intern _NET_WM_WINDOW_OPACITY atom")?
                .reply()
                .context("Failed to get reply for _NET_WM_WINDOW_OPACITY atom")?
                .atom,
            wm_class: conn
                .intern_atom(false, b"WM_CLASS")
                .context("Failed to intern WM_CLASS atom")?
                .reply()
                .context("Failed to get reply for WM_CLASS atom")?
                .atom,
            net_active_window: conn
                .intern_atom(false, b"_NET_ACTIVE_WINDOW")
                .context("Failed to intern _NET_ACTIVE_WINDOW atom")?
                .reply()
                .context("Failed to get reply for _NET_ACTIVE_WINDOW atom")?
                .atom,
            wm_change_state: conn
                .intern_atom(false, b"WM_CHANGE_STATE")
                .context("Failed to intern WM_CHANGE_STATE atom")?
                .reply()
                .context("Failed to get reply for WM_CHANGE_STATE atom")?
                .atom,
            wm_state: conn
                .intern_atom(false, b"WM_STATE")
                .context("Failed to intern WM_STATE atom")?
                .reply()
                .context("Failed to get reply for WM_STATE atom")?
                .atom,
            net_client_list: conn
                .intern_atom(false, b"_NET_CLIENT_LIST")
                .context("Failed to intern _NET_CLIENT_LIST atom")?
                .reply()
                .context("Failed to get reply for _NET_CLIENT_LIST atom")?
                .atom,
            net_wm_window_type: conn
                .intern_atom(false, b"_NET_WM_WINDOW_TYPE")
                .context("Failed to intern _NET_WM_WINDOW_TYPE atom")?
                .reply()
                .context("Failed to get reply for _NET_WM_WINDOW_TYPE atom")?
                .atom,
            net_wm_window_type_dock: conn
                .intern_atom(false, b"_NET_WM_WINDOW_TYPE_DOCK")
                .context("Failed to intern _NET_WM_WINDOW_TYPE_DOCK atom")?
                .reply()
                .context("Failed to get reply for _NET_WM_WINDOW_TYPE_DOCK atom")?
                .atom,
            net_wm_window_type_desktop: conn
                .intern_atom(false, b"_NET_WM_WINDOW_TYPE_DESKTOP")
                .context("Failed to intern _NET_WM_WINDOW_TYPE_DESKTOP atom")?
                .reply()
                .context("Failed to get reply for _NET_WM_WINDOW_TYPE_DESKTOP atom")?
                .atom,
            net_wm_window_type_toolbar: conn
                .intern_atom(false, b"_NET_WM_WINDOW_TYPE_TOOLBAR")
                .context("Failed to intern _NET_WM_WINDOW_TYPE_TOOLBAR atom")?
                .reply()
                .context("Failed to get reply for _NET_WM_WINDOW_TYPE_TOOLBAR atom")?
                .atom,
            net_wm_window_type_menu: conn
                .intern_atom(false, b"_NET_WM_WINDOW_TYPE_MENU")
                .context("Failed to intern _NET_WM_WINDOW_TYPE_MENU atom")?
                .reply()
                .context("Failed to get reply for _NET_WM_WINDOW_TYPE_MENU atom")?
                .atom,
            net_wm_window_type_utility: conn
                .intern_atom(false, b"_NET_WM_WINDOW_TYPE_UTILITY")
                .context("Failed to intern _NET_WM_WINDOW_TYPE_UTILITY atom")?
                .reply()
                .context("Failed to get reply for _NET_WM_WINDOW_TYPE_UTILITY atom")?
                .atom,
            net_wm_window_type_splash: conn
                .intern_atom(false, b"_NET_WM_WINDOW_TYPE_SPLASH")
                .context("Failed to intern _NET_WM_WINDOW_TYPE_SPLASH atom")?
                .reply()
                .context("Failed to get reply for _NET_WM_WINDOW_TYPE_SPLASH atom")?
                .atom,
            net_wm_window_type_dropdown_menu: conn
                .intern_atom(false, b"_NET_WM_WINDOW_TYPE_DROPDOWN_MENU")
                .context("Failed to intern _NET_WM_WINDOW_TYPE_DROPDOWN_MENU atom")?
                .reply()
                .context("Failed to get reply for _NET_WM_WINDOW_TYPE_DROPDOWN_MENU atom")?
                .atom,
            net_wm_window_type_popup_menu: conn
                .intern_atom(false, b"_NET_WM_WINDOW_TYPE_POPUP_MENU")
                .context("Failed to intern _NET_WM_WINDOW_TYPE_POPUP_MENU atom")?
                .reply()
                .context("Failed to get reply for _NET_WM_WINDOW_TYPE_POPUP_MENU atom")?
                .atom,
            net_wm_window_type_tooltip: conn
                .intern_atom(false, b"_NET_WM_WINDOW_TYPE_TOOLTIP")
                .context("Failed to intern _NET_WM_WINDOW_TYPE_TOOLTIP atom")?
                .reply()
                .context("Failed to get reply for _NET_WM_WINDOW_TYPE_TOOLTIP atom")?
                .atom,
            net_wm_window_type_notification: conn
                .intern_atom(false, b"_NET_WM_WINDOW_TYPE_NOTIFICATION")
                .context("Failed to intern _NET_WM_WINDOW_TYPE_NOTIFICATION atom")?
                .reply()
                .context("Failed to get reply for _NET_WM_WINDOW_TYPE_NOTIFICATION atom")?
                .atom,
            net_wm_window_type_combo: conn
                .intern_atom(false, b"_NET_WM_WINDOW_TYPE_COMBO")
                .context("Failed to intern _NET_WM_WINDOW_TYPE_COMBO atom")?
                .reply()
                .context("Failed to get reply for _NET_WM_WINDOW_TYPE_COMBO atom")?
                .atom,
            net_wm_window_type_dnd: conn
                .intern_atom(false, b"_NET_WM_WINDOW_TYPE_DND")
                .context("Failed to intern _NET_WM_WINDOW_TYPE_DND atom")?
                .reply()
                .context("Failed to get reply for _NET_WM_WINDOW_TYPE_DND atom")?
                .atom,
            net_supporting_wm_check: conn
                .intern_atom(false, b"_NET_SUPPORTING_WM_CHECK")
                .context("Failed to intern _NET_SUPPORTING_WM_CHECK atom")?
                .reply()
                .context("Failed to get reply for _NET_SUPPORTING_WM_CHECK atom")?
                .atom,
            net_wm_name: conn
                .intern_atom(false, b"_NET_WM_NAME")
                .context("Failed to intern _NET_WM_NAME atom")?
                .reply()
                .context("Failed to get reply for _NET_WM_NAME atom")?
                .atom,
            net_wm_visible_name: conn
                .intern_atom(false, b"_NET_WM_VISIBLE_NAME")
                .context("Failed to intern _NET_WM_VISIBLE_NAME atom")?
                .reply()
                .context("Failed to get reply for _NET_WM_VISIBLE_NAME atom")?
                .atom,
        })
    }
}

/// Pre-cached picture formats to avoid repeated expensive queries
#[derive(Debug)]
pub struct CachedFormats {
    pub rgb: Pictformat,
    /// A depth-32 picture format with alpha, for the overlay's offscreen pixmaps.
    pub argb: Pictformat,
    /// The ARGB8888 window visual for translucent previews, if the screen has one.
    /// `None` makes translucent previews fall back to `_NET_WM_WINDOW_OPACITY`.
    pub argb_window: Option<ArgbWindowVisual>,
}

/// A depth-32 TrueColor visual laid out as ARGB8888, with a colormap for creating windows.
///
/// A window whose visual differs from its parent's needs its own colormap and border pixel,
/// or the server answers BadMatch. The colormap is shared by all previews and is freed by the
/// server when the connection closes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArgbWindowVisual {
    pub visual: Visualid,
    /// The picture format Render uses for windows with this visual.
    pub format: Pictformat,
    pub colormap: Colormap,
}

/// Whether `format` stores 8-bit alpha, red, green and blue at shifts 24, 16, 8 and 0.
fn is_argb8888(format: &Pictforminfo) -> bool {
    let d = &format.direct;
    format.type_ == PictType::DIRECT
        && format.depth == x11::ARGB_DEPTH
        && (d.alpha_shift, d.alpha_mask) == (24, 0xff)
        && (d.red_shift, d.red_mask) == (16, 0xff)
        && (d.green_shift, d.green_mask) == (8, 0xff)
        && (d.blue_shift, d.blue_mask) == (0, 0xff)
}

impl CachedFormats {
    pub fn new(conn: &RustConnection, screen: &Screen) -> Result<Self> {
        let formats_reply = conn
            .render_query_pict_formats()
            .context("Failed to query RENDER picture formats")?
            .reply()
            .context("Failed to get RENDER formats reply")?;

        let rgb = formats_reply
            .formats
            .iter()
            .find(|f| f.depth == screen.root_depth && f.direct.alpha_mask == 0)
            .ok_or_else(|| anyhow::anyhow!("No RGB format found for depth {}", screen.root_depth))?
            .id;

        let argb = formats_reply
            .formats
            .iter()
            .find(|f| f.depth == x11::ARGB_DEPTH && f.direct.alpha_mask != 0)
            .ok_or_else(|| anyhow::anyhow!("No ARGB format found for depth {}", x11::ARGB_DEPTH))?
            .id;

        let argb_window = find_argb_window_visual(conn, screen, &formats_reply);
        match argb_window {
            Some(found) => debug!(
                visual = found.visual,
                "Translucent previews use an ARGB8888 window visual"
            ),
            None => warn!(
                "No ARGB8888 window visual; translucent previews fall back to _NET_WM_WINDOW_OPACITY"
            ),
        }

        Ok(Self {
            rgb,
            argb,
            argb_window,
        })
    }
}

/// Finds a TrueColor visual on `screen` whose Render format is ARGB8888, and makes its colormap.
fn find_argb_window_visual(
    conn: &RustConnection,
    screen: &Screen,
    formats: &x11rb::protocol::render::QueryPictFormatsReply,
) -> Option<ArgbWindowVisual> {
    let screen_index = conn
        .setup()
        .roots
        .iter()
        .position(|candidate| candidate.root == screen.root)?;
    let true_color = |visual: Visualid| {
        screen
            .allowed_depths
            .iter()
            .filter(|depth| depth.depth == x11::ARGB_DEPTH)
            .flat_map(|depth| &depth.visuals)
            .any(|info| {
                info.visual_id == visual
                    && info.class == VisualClass::TRUE_COLOR
                    && (info.red_mask, info.green_mask, info.blue_mask) == (0xff_0000, 0xff00, 0xff)
            })
    };
    let (visual, format) = formats
        .screens
        .get(screen_index)?
        .depths
        .iter()
        .filter(|depth| depth.depth == x11::ARGB_DEPTH)
        .flat_map(|depth| &depth.visuals)
        .filter(|pict_visual| true_color(pict_visual.visual))
        .find_map(|pict_visual| {
            formats
                .formats
                .iter()
                .find(|format| format.id == pict_visual.format && is_argb8888(format))
                .map(|format| (pict_visual.visual, format.id))
        })?;
    let created = (|| -> Result<Colormap> {
        let colormap = conn.generate_id()?;
        conn.create_colormap(ColormapAlloc::NONE, colormap, screen.root, visual)
            .map_err(ReplyError::from)
            .and_then(|cookie| cookie.check())?;
        Ok(colormap)
    })();
    match created {
        Ok(colormap) => Some(ArgbWindowVisual {
            visual,
            format,
            colormap,
        }),
        Err(error) => {
            warn!(visual, error = ?error, "Failed to create a colormap for the ARGB visual");
            None
        }
    }
}

/// Converts standard float values to the 16.16 fixed-point format required by the X11 Render extension
pub fn to_fixed(v: f32) -> Fixed {
    (v * fixed_point::MULTIPLIER).round() as Fixed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_to_fixed_whole_numbers() {
        assert_eq!(to_fixed(1.0), 65536);
        assert_eq!(to_fixed(2.0), 131072);
        assert_eq!(to_fixed(0.0), 0);
    }

    #[test]
    fn test_to_fixed_fractional() {
        // 0.5 * 65536 = 32768
        assert_eq!(to_fixed(0.5), 32768);

        // 1.5 * 65536 = 98304
        assert_eq!(to_fixed(1.5), 98304);

        // 0.25 * 65536 = 16384
        assert_eq!(to_fixed(0.25), 16384);
    }

    #[test]
    fn test_to_fixed_negative() {
        assert_eq!(to_fixed(-1.0), -65536);
        assert_eq!(to_fixed(-0.5), -32768);
    }

    #[test]
    fn test_to_fixed_rounding() {
        // Test that rounding works correctly
        let result = to_fixed(1.0 / 3.0);
        // 1/3 * 65536 ≈ 21845.33, should round to 21845
        assert_eq!(result, 21845);
    }

    #[test]
    fn test_to_fixed_large_values() {
        // Test with screen coordinate scale values
        assert_eq!(to_fixed(1920.0), 1920 * 65536);
        assert_eq!(to_fixed(1080.0), 1080 * 65536);
    }
}
