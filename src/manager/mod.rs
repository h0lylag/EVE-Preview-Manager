//! Manager module - administrative interface for profile and daemon lifecycle

mod app;
pub mod components;
mod instance_lock;
mod key_capture;
mod native_window;
pub mod state;
pub mod utils;
mod window_lifecycle;
pub mod x11_utils;

pub use app::run_manager;
