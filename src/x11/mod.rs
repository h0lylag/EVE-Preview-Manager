//! X11 u window detection.

mod compositor;
mod context;
mod ops;
mod query;
mod resources;

pub use compositor::CompositorState;
pub use context::{AppContext, ArgbWindowVisual, CachedAtoms, CachedFormats, to_fixed};
pub use ops::*;
pub use query::*;
pub use resources::{PendingResources, free_picture, free_pixmap};
