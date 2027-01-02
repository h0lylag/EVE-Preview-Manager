//! Whether a compositing manager runs on the preview screen.

use std::cell::Cell;

use anyhow::{Context, Result};
use tracing::debug;
use x11rb::NONE;
use x11rb::errors::ReplyError;
use x11rb::protocol::xfixes::{ConnectionExt as XFixesExt, SelectionEventMask};
use x11rb::protocol::xproto::{Atom, ConnectionExt as _, Window};
use x11rb::rust_connection::RustConnection;

/// Follows the owner of `_NET_WM_CM_S{screen}`, the selection a compositing manager holds.
///
/// Translucent previews carry their alpha in premultiplied pixels. A compositor blends them;
/// without one the X server shows the pixels as they are, so a translucent preview would look
/// darker instead of see-through. Previews are drawn opaque while no compositor runs, which is
/// how `_NET_WM_WINDOW_OPACITY` behaved then. KWin on Wayland owns this selection on Xwayland.
#[derive(Debug)]
pub struct CompositorState {
    selection: Atom,
    active: Cell<bool>,
}

impl CompositorState {
    /// Reads the current owner once, without following changes; see [`Self::watch`].
    pub fn new(conn: &RustConnection, screen_num: usize) -> Result<Self> {
        let name = format!("_NET_WM_CM_S{screen_num}");
        let selection = conn
            .intern_atom(false, name.as_bytes())
            .with_context(|| format!("Failed to intern {name} atom"))?
            .reply()
            .with_context(|| format!("Failed to get reply for {name} atom"))?
            .atom;
        let state = Self {
            selection,
            active: Cell::new(false),
        };
        state.read_owner(conn)?;
        Ok(state)
    }

    /// Follows owner changes through XFIXES `SelectionNotify` events on `root`.
    ///
    /// The owner is read again after subscribing, so a compositor that starts or stops before
    /// the subscription takes effect is not missed.
    pub fn watch(&self, conn: &RustConnection, root: Window) -> Result<()> {
        conn.xfixes_query_version(5, 0)
            .context("Failed to query the XFIXES version")?
            .reply()
            .context("Failed to get the XFIXES version reply")?;
        conn.xfixes_select_selection_input(
            root,
            self.selection,
            SelectionEventMask::SET_SELECTION_OWNER
                | SelectionEventMask::SELECTION_WINDOW_DESTROY
                | SelectionEventMask::SELECTION_CLIENT_CLOSE,
        )
        .map_err(ReplyError::from)
        .and_then(|cookie| cookie.check())
        .context("Failed to follow the compositing manager selection")?;
        self.read_owner(conn)
    }

    fn read_owner(&self, conn: &RustConnection) -> Result<()> {
        let owner = conn
            .get_selection_owner(self.selection)
            .context("Failed to query the compositing manager selection")?
            .reply()
            .context("Failed to get the compositing manager selection owner")?
            .owner;
        self.update_owner(owner);
        Ok(())
    }

    /// The `_NET_WM_CM_S{screen}` atom, to match XFIXES events against.
    pub fn selection(&self) -> Atom {
        self.selection
    }

    /// Whether a compositing manager owns the selection.
    pub fn is_active(&self) -> bool {
        self.active.get()
    }

    /// Records the selection's owner (`NONE` when released); returns whether the state changed.
    pub fn update_owner(&self, owner: Window) -> bool {
        let active = owner != NONE;
        let changed = self.active.replace(active) != active;
        if changed {
            debug!(owner, active, "Compositing manager state changed");
        }
        changed
    }
}
