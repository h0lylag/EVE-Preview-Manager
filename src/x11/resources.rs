//! Best-effort release of X resources, and a guard for resources still being set up.

use tracing::error;
use x11rb::protocol::render::{ConnectionExt as RenderExt, Picture};
use x11rb::protocol::xproto::{ConnectionExt as XprotoExt, Pixmap};
use x11rb::rust_connection::RustConnection;

/// Frees a picture without waiting; a picture of a destroyed window is already gone.
pub fn free_picture(conn: &RustConnection, picture: Picture) {
    match conn.render_free_picture(picture) {
        Ok(cookie) => cookie.ignore_error(),
        Err(error) => error!(picture, error = %error, "Failed to free picture"),
    }
}

/// Frees a pixmap without waiting.
pub fn free_pixmap(conn: &RustConnection, pixmap: Pixmap) {
    match conn.free_pixmap(pixmap) {
        Ok(cookie) => cookie.ignore_error(),
        Err(error) => error!(pixmap, error = %error, "Failed to free pixmap"),
    }
}

/// X resources made for a step that has not finished yet. They are freed on drop unless the
/// step succeeds and calls [`Self::keep`], so a failure part way leaks nothing.
pub struct PendingResources<'c> {
    conn: &'c RustConnection,
    pub pictures: Vec<Picture>,
    pub pixmaps: Vec<Pixmap>,
}

impl<'c> PendingResources<'c> {
    pub fn new(conn: &'c RustConnection) -> Self {
        Self {
            conn,
            pictures: Vec::new(),
            pixmaps: Vec::new(),
        }
    }

    /// Hands the resources to their owner.
    pub fn keep(mut self) {
        self.pictures.clear();
        self.pixmaps.clear();
    }
}

impl Drop for PendingResources<'_> {
    fn drop(&mut self) {
        // Pictures first: a picture holds a reference to its pixmap.
        for &picture in &self.pictures {
            free_picture(self.conn, picture);
        }
        for &pixmap in &self.pixmaps {
            free_pixmap(self.conn, pixmap);
        }
    }
}
