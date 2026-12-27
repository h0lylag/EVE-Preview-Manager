use anyhow::{Context, Result};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, Window};

use crate::x11::{CachedAtoms, get_window_class, get_window_title};

#[derive(Clone, Debug)]
pub struct WindowInfo {
    #[allow(dead_code)]
    pub id: Window,
    pub title: String,
    pub class: String,
}

pub fn get_running_applications() -> Result<Vec<WindowInfo>> {
    let (conn, screen_num) = x11rb::connect(None).context("Failed to connect to X11")?;
    let screen = &conn.setup().roots[screen_num];

    let atoms = CachedAtoms::new(&conn).context("Failed to intern X11 atoms")?;

    // Get list of windows
    let reply = conn
        .get_property(
            false,
            screen.root,
            atoms.net_client_list,
            AtomEnum::WINDOW,
            0,
            1024, // Expect reasonable number of windows
        )?
        .reply()
        .context("Failed to get _NET_CLIENT_LIST")?;

    let mut windows = Vec::new();

    if let Some(values) = reply.value32() {
        for window in values {
            // The daemon matches rules against the same class and title. A window that closes
            // while the list is read has neither.
            let class = get_window_class(&conn, window, &atoms)
                .ok()
                .flatten()
                .unwrap_or_default();
            let title = get_window_title(&conn, window, &atoms).unwrap_or_default();

            // Basic filtering
            if !class.is_empty() && !title.is_empty() {
                // Determine if we should show it
                // Skip EVE Preview Manager itself?
                if class != "eve-preview-manager" && class != "com.evepreview.manager" {
                    windows.push(WindowInfo {
                        id: window,
                        title,
                        class,
                    });
                }
            }
        }
    }

    // Sort by class for easier reading
    windows.sort_by(|a, b| a.class.cmp(&b.class).then(a.title.cmp(&b.title)));

    Ok(windows)
}
