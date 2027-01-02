use anyhow::{Context, Result};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::Window;

use crate::x11::{
    CachedAtoms, get_client_list, get_window_class, get_window_title, is_epm_window_class,
};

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

    let mut windows = Vec::new();
    for window in get_client_list(&conn, screen, &atoms)? {
        // The daemon matches rules against the same class and title. A window that closes
        // while the list is read has neither.
        let class = get_window_class(&conn, window, &atoms)
            .ok()
            .flatten()
            .unwrap_or_default();
        let title = get_window_title(&conn, window, &atoms).unwrap_or_default();

        // The daemon never previews EPM's own windows.
        if !class.is_empty() && !title.is_empty() && !is_epm_window_class(&class) {
            windows.push(WindowInfo {
                id: window,
                title,
                class,
            });
        }
    }

    // Sort by class for easier reading
    windows.sort_by(|a, b| a.class.cmp(&b.class).then(a.title.cmp(&b.title)));

    Ok(windows)
}
