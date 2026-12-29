//! The Manager's own X11 window, for what eframe cannot ask of the window manager.

use anyhow::{Context, Result, bail};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use x11rb::connection::Connection;
use x11rb::properties::{WmSizeHints, WmSizeHintsSpecification};
use x11rb::protocol::xproto::*;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use crate::x11::{CachedAtoms, activate_window};

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        _NET_FRAME_EXTENTS,
        _NET_WM_STATE,
        _NET_WM_STATE_MAXIMIZED_HORZ,
        _NET_WM_STATE_MAXIMIZED_VERT,
    }
}

/// What the window manager forgets about a window that is hidden.
struct Place {
    /// The outer corner of the window's frame.
    x: i32,
    y: i32,
    maximized: Vec<Atom>,
}

pub(crate) struct NativeWindow {
    conn: RustConnection,
    screen: Screen,
    cached_atoms: CachedAtoms,
    atoms: Atoms,
    window: Window,
    hidden_from: Option<Place>,
}

impl NativeWindow {
    pub(crate) fn new(handle: &impl HasWindowHandle) -> Result<Self> {
        let handle = handle
            .window_handle()
            .context("The Manager has no native window")?;
        let window = match handle.as_raw() {
            RawWindowHandle::Xlib(handle) => Window::try_from(handle.window)?,
            RawWindowHandle::Xcb(handle) => handle.window.get(),
            other => bail!("The Manager's window is not an X11 window: {other:?}"),
        };
        Self::connect(window)
    }

    fn connect(window: Window) -> Result<Self> {
        let (conn, screen) = x11rb::connect(None).context("Failed to connect to X11")?;
        let atoms = Atoms::new(&conn)?.reply()?;
        Ok(Self {
            screen: conn.setup().roots[screen].clone(),
            cached_atoms: CachedAtoms::new(&conn)?,
            atoms,
            conn,
            window,
            hidden_from: None,
        })
    }

    /// Take the window off the screen and out of the taskbar, also when it is minimized.
    ///
    /// winit only unmaps the window. That changes nothing for a minimized one that the window
    /// manager has unmapped already, so it would stay in the taskbar. ICCCM 4.1.4 has the client
    /// send an UnmapNotify as well:
    /// <https://www.x.org/releases/X11R7.7/doc/xorg-docs/icccm/icccm.html>.
    pub(crate) fn hide(&mut self) -> Result<()> {
        self.hidden_from = Some(self.place()?);
        self.conn.unmap_window(self.window)?.check()?;
        let event = UnmapNotifyEvent {
            response_type: UNMAP_NOTIFY_EVENT,
            sequence: 0,
            event: self.screen.root,
            window: self.window,
            from_configure: false,
        };
        let mask = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
        self.conn
            .send_event(false, self.screen.root, mask, event)?
            .check()?;
        Ok(())
    }

    /// Have the window manager put a hidden window back where it was. Call it before the window
    /// is shown.
    pub(crate) fn restore_place(&mut self) -> Result<()> {
        let Some(place) = self.hidden_from.take() else {
            return Ok(());
        };
        // Window managers place a new window themselves unless the user chose its position.
        let mut hints = WmSizeHints::get_normal_hints(&self.conn, self.window)?
            .reply()?
            .unwrap_or_default();
        hints.position = Some((WmSizeHintsSpecification::UserSpecified, place.x, place.y));
        hints.set_normal_hints(&self.conn, self.window)?.check()?;
        let position = ConfigureWindowAux::new().x(place.x).y(place.y);
        self.conn
            .configure_window(self.window, &position)?
            .check()?;
        self.conn
            .change_property32(
                PropMode::REPLACE,
                self.window,
                self.atoms._NET_WM_STATE,
                AtomEnum::ATOM,
                &place.maximized,
            )?
            .check()?;
        Ok(())
    }

    /// Whether the window is on the screen, so that the window manager accepts requests for it.
    pub(crate) fn is_mapped(&self) -> Result<bool> {
        let attributes = self.conn.get_window_attributes(self.window)?.reply()?;
        Ok(attributes.map_state == MapState::VIEWABLE)
    }

    /// Bring the window to the front, also from the taskbar.
    ///
    /// The request counts as one from a taskbar. Window managers may refuse one from the window
    /// itself, because the click was on the tray icon and not in the window.
    pub(crate) fn activate(&self) -> Result<()> {
        let (conn, atoms) = (&self.conn, &self.cached_atoms);
        activate_window(conn, &self.screen, atoms, self.window, x11rb::CURRENT_TIME)
    }

    fn place(&self) -> Result<Place> {
        let (window, root) = (self.window, self.screen.root);
        let corner = self.conn.translate_coordinates(window, root, 0, 0)?;
        let extents = self.property(self.atoms._NET_FRAME_EXTENTS, AtomEnum::CARDINAL)?;
        let states = self.property(self.atoms._NET_WM_STATE, AtomEnum::ATOM)?;
        let corner = corner.reply()?;
        let (left, top) = match extents[..] {
            [left, _right, top, _bottom] => (i32::try_from(left)?, i32::try_from(top)?),
            _ => (0, 0),
        };
        let maximized = [
            self.atoms._NET_WM_STATE_MAXIMIZED_HORZ,
            self.atoms._NET_WM_STATE_MAXIMIZED_VERT,
        ];
        Ok(Place {
            x: i32::from(corner.dst_x) - left,
            y: i32::from(corner.dst_y) - top,
            maximized: states
                .into_iter()
                .filter(|state| maximized.contains(state))
                .collect(),
        })
    }

    fn property(&self, property: Atom, kind: AtomEnum) -> Result<Vec<u32>> {
        let reply = self
            .conn
            .get_property(false, self.window, property, kind, 0, 64)?
            .reply()?;
        Ok(reply.value32().into_iter().flatten().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use x11rb::protocol::Event;

    #[test]
    #[ignore = "requires isolated Xvfb and EPM_X11_TESTS=1"]
    fn a_minimized_window_is_withdrawn_and_comes_back_in_its_place() {
        assert_eq!(std::env::var("EPM_X11_TESTS").as_deref(), Ok("1"));
        // Without a window manager, this connection sees what one would be told.
        let (conn, screen) = x11rb::connect(None).unwrap();
        let screen = conn.setup().roots[screen].clone();
        let mask = EventMask::SUBSTRUCTURE_NOTIFY;
        let watch = ChangeWindowAttributesAux::new().event_mask(mask);
        conn.change_window_attributes(screen.root, &watch)
            .unwrap()
            .check()
            .unwrap();
        let window = conn.generate_id().unwrap();
        conn.create_window(
            screen.root_depth,
            window,
            screen.root,
            130,
            150,
            300,
            200,
            0,
            WindowClass::INPUT_OUTPUT,
            screen.root_visual,
            &CreateWindowAux::new(),
        )
        .unwrap()
        .check()
        .unwrap();
        let mut native = NativeWindow::connect(window).unwrap();
        let set = |property, kind: AtomEnum, values: &[u32]| {
            conn.change_property32(PropMode::REPLACE, window, property, kind, values)
                .unwrap()
                .check()
                .unwrap();
        };
        let maximized = native.atoms._NET_WM_STATE_MAXIMIZED_VERT;
        let hidden = native.cached_atoms.net_wm_state_hidden;
        set(
            native.atoms._NET_FRAME_EXTENTS,
            AtomEnum::CARDINAL,
            &[3, 4, 25, 6],
        );
        set(
            native.atoms._NET_WM_STATE,
            AtomEnum::ATOM,
            &[hidden, maximized],
        );

        // The window is not mapped, like a minimized one.
        assert!(!native.is_mapped().unwrap());
        native.hide().unwrap();
        conn.get_input_focus().unwrap().reply().unwrap();
        let mut told = false;
        while let Some(event) = conn.poll_for_event().unwrap() {
            told |= matches!(event, Event::UnmapNotify(event) if event.window == window);
        }
        assert!(told, "the window manager was not told");

        native.restore_place().unwrap();
        let hints = WmSizeHints::get_normal_hints(&conn, window).unwrap();
        let position = hints.reply().unwrap().unwrap().position;
        assert!(
            matches!(
                position,
                Some((WmSizeHintsSpecification::UserSpecified, 127, 125))
            ),
            "{position:?}"
        );
        let state = native.property(native.atoms._NET_WM_STATE, AtomEnum::ATOM);
        assert_eq!(state.unwrap(), [maximized]);

        conn.map_window(window).unwrap().check().unwrap();
        assert!(native.is_mapped().unwrap());
    }
}
