#![allow(clippy::collapsible_if)]
#[cfg(target_os = "linux")]
use eframe::egui;
#[cfg(target_os = "linux")]
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
#[cfg(target_os = "linux")]
use tokio::sync::watch;

#[cfg(target_os = "linux")]
use crate::manager::{
    state::SharedState, utils::load_tray_icon_pixmap, window_lifecycle::ShowWindowSignal,
};

/// System tray icon integration handling menu events and status updates
#[cfg(target_os = "linux")]
pub struct AppTray {
    pub state: Arc<Mutex<SharedState>>,
    pub ctx: egui::Context,
    pub is_flatpak: bool,
    pub(crate) show_window_signal: ShowWindowSignal,
    /// Whether the desktop shows the icon.
    pub(crate) ready: Arc<AtomicBool>,
    /// Whether the desktop has a tray service, as ksni last reported it.
    pub(crate) online: watch::Sender<bool>,
}

#[cfg(target_os = "linux")]
impl AppTray {
    fn request_show_window(&self) {
        self.show_window_signal.request();
        self.ctx.request_repaint();
    }
}

#[cfg(target_os = "linux")]
impl ksni::Tray for AppTray {
    fn id(&self) -> String {
        if self.is_flatpak {
            "com.evepreview.manager".into()
        } else {
            "eve-preview-manager".into()
        }
    }

    fn icon_name(&self) -> String {
        if self.is_flatpak {
            "com.evepreview.manager".into()
        } else {
            "eve-preview-manager".into()
        }
    }

    fn title(&self) -> String {
        "EVE Preview Manager".into()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        load_tray_icon_pixmap()
            .map(|icon| vec![icon])
            .unwrap_or_default()
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        self.request_show_window();
    }

    /// ksni calls this before it registers the icon again, and `watcher_offline` if that fails.
    /// The tray thread sets `ready` once the icon is registered.
    fn watcher_online(&self) {
        tracing::info!("The system tray is back");
        self.online.send_replace(true);
    }

    fn watcher_offline(&self, reason: ksni::OfflineReason) -> bool {
        tracing::warn!(?reason, "The system tray is gone");
        self.ready.store(false, Ordering::Release);
        self.online.send_replace(false);
        // Keep the icon's service running for when the tray returns.
        true
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::*;

        // Lock state to get current info
        let (current_profile_idx, profile_names) = {
            if let Ok(state) = self.state.lock() {
                let profile_names: Vec<String> = state
                    .config
                    .profiles
                    .iter()
                    .map(|p| p.profile_name.clone())
                    .collect();
                let idx = state.config.active_profile_idx();
                (idx, profile_names)
            } else {
                (0, vec!["default".to_string()])
            }
        };

        vec![
            // Show Window item
            StandardItem {
                label: "Show Window".into(),
                activate: Box::new(|this: &mut AppTray| {
                    this.request_show_window();
                }),
                ..Default::default()
            }
            .into(),
            // Separator
            MenuItem::Separator,
            // Refresh item
            StandardItem {
                label: "Refresh".into(),
                activate: Box::new(|this: &mut AppTray| {
                    if let Ok(mut state) = this.state.lock() {
                        state.reload_daemon_config();
                    }
                    this.ctx.request_repaint();
                }),
                ..Default::default()
            }
            .into(),
            // Separator
            MenuItem::Separator,
            // Profile selector (radio group)
            RadioGroup {
                selected: current_profile_idx,
                // The desktop may still show this menu after the profiles were replaced, so
                // the click means the name on its row, not the row's number.
                select: Box::new({
                    let names = profile_names.clone();
                    move |this: &mut AppTray, row| {
                        if let (Some(name), Ok(mut state)) = (names.get(row), this.state.lock()) {
                            let profiles = &state.config.profiles;
                            match profiles.iter().position(|p| p.profile_name == *name) {
                                Some(idx) => {
                                    state.switch_profile(idx);
                                }
                                None => tracing::warn!(%name, "Tray menu named a removed profile"),
                            }
                        }
                        this.ctx.request_repaint();
                    }
                }),
                options: profile_names
                    .iter()
                    .map(|name| RadioItem {
                        label: name.clone(),
                        ..Default::default()
                    })
                    .collect(),
            }
            .into(),
            // Separator
            MenuItem::Separator,
            // Save Thumbnail Positions
            StandardItem {
                label: "Save Thumbnail Positions".into(),
                activate: Box::new(|this: &mut AppTray| {
                    if let Ok(mut state) = this.state.lock() {
                        if let Err(e) = state.save_thumbnail_positions() {
                            tracing::error!("Failed to save thumbnail positions: {}", e);
                        }
                    }
                }),
                ..Default::default()
            }
            .into(),
            // Separator
            MenuItem::Separator,
            // Quit item
            StandardItem {
                label: "Quit".into(),
                activate: Box::new(|this: &mut AppTray| {
                    if let Ok(mut state) = this.state.lock() {
                        state.should_quit = true;
                    }
                    this.ctx.request_repaint();
                }),
                ..Default::default()
            }
            .into(),
        ]
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::config::profile::{Config, Profile};
    use ksni::Tray as _;

    fn config(names: &[&str]) -> Config {
        let mut config = Config {
            profiles: names
                .iter()
                .map(|name| Profile::default_with_name((*name).into(), String::new()))
                .collect(),
            ..Config::default()
        };
        config.global.selected_profile = names[0].into();
        config
    }

    fn profile_menu(tray: &AppTray) -> ksni::menu::RadioGroup<AppTray> {
        let group = tray.menu().into_iter().find_map(|item| match item {
            ksni::MenuItem::RadioGroup(group) => Some(group),
            _ => None,
        });
        group.expect("the menu should list the profiles")
    }

    /// The desktop keeps showing the old menu until it fetches a new one.
    #[test]
    fn an_outdated_menu_selects_the_profile_it_names_or_nothing() {
        for (replacement, clicked, expected) in [
            (&["A", "C"][..], "B", "A"),
            (&["A", "New", "B"][..], "B", "B"),
            (&["B"][..], "A", "B"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.json");
            let old = config(&["A", "B"]);
            old.save_to(&path).unwrap();
            let state = Arc::new(Mutex::new(SharedState::at_path(old, &path)));
            let mut tray = AppTray {
                state: state.clone(),
                ctx: egui::Context::default(),
                is_flatpak: false,
                show_window_signal: ShowWindowSignal::default(),
                ready: Arc::default(),
                online: watch::Sender::default(),
            };
            let menu = profile_menu(&tray);
            let labels: Vec<_> = menu.options.iter().map(|item| item.label.clone()).collect();
            assert_eq!((menu.selected, labels), (0, vec!["A".into(), "B".into()]));
            let row = menu.options.iter().position(|item| item.label == clicked);

            config(replacement).save_to(&path).unwrap();
            state.lock().unwrap().discard_changes().unwrap();
            (menu.select)(&mut tray, row.unwrap());

            let mut state = state.lock().unwrap();
            assert_eq!(state.config.global.selected_profile, expected);
            assert_eq!(
                state.config.profiles[state.config.active_profile_idx()].profile_name,
                expected
            );
            state.stop_daemon().unwrap();
            drop(state);
            let current = profile_menu(&tray);
            assert_eq!(current.options[current.selected].label, expected);
        }
    }
}
