//! Daemon main loop and runtime initialization

mod activation;
mod border_update;
mod cycle_state;
mod damage_metrics;
mod dispatcher;
mod focus;
pub mod font;
mod group_drag;
mod hotkeys;
mod kwin;
mod main_loop;
mod manager_link;

pub mod handlers;
mod overlay;
mod preview_visibility;
mod renderer;
mod session_state;
mod snapping;
mod source_registry;
mod thumbnail;
pub mod window_detection;

pub use crate::input::evdev_backend::list_input_devices;
pub use font::{list_fonts, select_best_default_font};
pub use main_loop::run_daemon;
