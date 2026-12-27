//! Application manager - primary interface for configuration and daemon control

#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use eframe::{NativeOptions, egui};
use tracing::{debug, error, info, warn};

#[cfg(target_os = "linux")]
use ksni::TrayMethods;
#[cfg(target_os = "linux")]
use tokio::sync::watch;

use super::components;
use crate::common::constants::manager_ui::*;
use crate::config::backup::BackupManager;
use crate::config::profile::{Config, UnusableConfig};
use crate::manager::components::profile_selector::{ProfileAction, ProfileSelector};
#[cfg(target_os = "linux")]
use crate::manager::components::tray::{AppTray, TrayWatcher, tray_service_exists};
use crate::manager::state::core::SaveMode;
use crate::manager::state::{ManagerTab, SharedState, StatusMessage};
use crate::manager::utils::load_window_icon;
use crate::manager::window_lifecycle::{StartupMode, WindowConditions, WindowLifecycle};

struct ManagerApp {
    state: Arc<Mutex<SharedState>>,

    // UI-only state (doesn't need to be shared deeply)
    profile_selector: ProfileSelector,
    behavior_settings_state: components::behavior_settings::BehaviorSettingsState,
    hotkey_settings_state: components::hotkey_settings::HotkeySettingsState,
    visual_settings_state: components::visual_settings::VisualSettingsState,
    characters_state: components::characters::CharactersState,
    sources_state: components::sources::SourcesTab,
    #[cfg(target_os = "linux")]
    shutdown_signal: std::sync::Arc<tokio::sync::Notify>,
    #[cfg(target_os = "linux")]
    update_signal: std::sync::Arc<tokio::sync::Notify>,
    #[cfg(target_os = "linux")]
    tray_ready: Arc<AtomicBool>,

    active_tab: ManagerTab,
    window_lifecycle: WindowLifecycle,
}

/// Recovery owns no Manager resources, so closing it cannot save configuration.
enum Application {
    Recovery {
        path: std::path::PathBuf,
        error: String,
        /// Profiles to choose from when the file is fine except for its selection.
        choices: Vec<String>,
        debug_mode: bool,
    },
    Running(Box<ManagerApp>),
}

#[derive(Debug, PartialEq, Eq)]
enum RecoveryAction {
    None,
    Retry,
    UseProfile(String),
}

fn profile_choices(error: &anyhow::Error) -> Vec<String> {
    match error.downcast_ref() {
        Some(UnusableConfig::MissingSelection { available, .. }) => available.clone(),
        Some(UnusableConfig::NoProfiles) | None => Vec::new(),
    }
}

impl Application {
    fn recovery_ui(&mut self, ui: &mut egui::Ui) -> RecoveryAction {
        let Self::Recovery {
            path,
            error,
            choices,
            ..
        } = self
        else {
            return RecoveryAction::None;
        };
        let mut action = RecoveryAction::None;
        egui::CentralPanel::default().show(ui, |ui| {
            ui.heading("Unable to load configuration");
            ui.label("Repair or restore the configuration file, then click Retry. No settings will be saved while this window is open, unless you choose a profile below.");
            ui.add_space(10.0);
            ui.add(egui::Label::new(path.display().to_string()).selectable(true).wrap());
            egui::ScrollArea::vertical().max_height(240.0).show(ui, |ui| {
                ui.add(egui::Label::new(error.as_str()).selectable(true).wrap());
            });
            if !choices.is_empty() {
                ui.label("Choose the profile to use. This updates the configuration file:");
                ui.horizontal_wrapped(|ui| {
                    for name in choices.iter() {
                        if ui.button(name).clicked() {
                            action = RecoveryAction::UseProfile(name.clone());
                        }
                    }
                });
                ui.add_space(10.0);
            }
            ui.horizontal(|ui| {
                if ui.button("Retry").clicked() {
                    action = RecoveryAction::Retry;
                }
                if ui.button("Quit").clicked() {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
        });
        action
    }

    /// Record the chosen profile in the file, then load it as Retry does.
    fn use_profile_with(
        &mut self,
        ctx: &egui::Context,
        name: &str,
        create_manager: impl FnOnce(&egui::Context, Config, bool) -> ManagerApp,
    ) {
        let Self::Recovery { path, error, .. } = self else {
            return;
        };
        if let Err(err) = Config::select_profile_in(path, name) {
            *error = format!("{err:#}");
            error!(error = %error, "Failed to record the chosen profile");
            return;
        }
        self.retry_with(ctx, create_manager);
    }

    fn start_with(
        ctx: &egui::Context,
        config: Result<Config>,
        path: std::path::PathBuf,
        debug_mode: bool,
        create_manager: impl FnOnce(&egui::Context, Config, bool) -> ManagerApp,
    ) -> Self {
        match config {
            Ok(config) => Self::Running(Box::new(create_manager(ctx, config, debug_mode))),
            Err(error) => Self::Recovery {
                path,
                choices: profile_choices(&error),
                error: format!("{error:#}"),
                debug_mode,
            },
        }
    }

    fn retry_with(
        &mut self,
        ctx: &egui::Context,
        create_manager: impl FnOnce(&egui::Context, Config, bool) -> ManagerApp,
    ) {
        let Self::Recovery {
            path,
            error,
            choices,
            debug_mode,
        } = self
        else {
            return;
        };
        match Config::read_from(path) {
            Ok(config) => {
                ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(
                    config.global.window_width as f32,
                    config.global.window_height as f32,
                )));
                let manager = create_manager(ctx, config, *debug_mode);
                // A user who just recovered their settings should see the Manager.
                manager.window_lifecycle.show_signal().request();
                *self = Self::Running(Box::new(manager));
                ctx.request_repaint();
            }
            Err(err) => {
                *choices = profile_choices(&err);
                *error = format!("{err:#}");
                error!(error = %error, "Configuration retry failed");
            }
        }
    }
}

impl eframe::App for Application {
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        if let Self::Running(manager) = self {
            manager.raw_input_hook(ctx, raw_input);
        }
    }

    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        if let Self::Running(manager) = self {
            manager.logic(ctx, frame);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        match self {
            Self::Running(manager) => manager.ui(ui, frame),
            Self::Recovery { .. } => match self.recovery_ui(ui) {
                RecoveryAction::None => {}
                RecoveryAction::Retry => self.retry_with(ui.ctx(), ManagerApp::new),
                RecoveryAction::UseProfile(name) => {
                    self.use_profile_with(ui.ctx(), &name, ManagerApp::new);
                }
            },
        }
    }

    fn on_exit(&mut self, gl: Option<&eframe::glow::Context>) {
        if let Self::Running(manager) = self {
            manager.on_exit(gl);
        }
    }
}

fn window_startup_mode(config: &Config) -> StartupMode {
    if config.global.minimize_to_tray && config.global.start_minimized_to_tray {
        StartupMode::HideWhenTrayReady
    } else {
        StartupMode::Show
    }
}

impl ManagerApp {
    fn new(ctx: &egui::Context, config: Config, debug_mode: bool) -> Self {
        debug!("Initializing Manager (debug_mode={})", debug_mode);

        let startup_mode = window_startup_mode(&config);
        let window_lifecycle = WindowLifecycle::new(startup_mode);
        #[cfg(target_os = "linux")]
        let show_window_signal = window_lifecycle.show_signal();

        // Run auto-backup if enabled
        if config.global.backup_enabled {
            if BackupManager::should_run_auto_backup(config.global.backup_interval_days, None) {
                info!("Auto-backup triggered due to interval expiration");
                match BackupManager::create_backup(false, None) {
                    Ok(_) => {
                        if let Err(e) =
                            BackupManager::prune_backups(config.global.backup_retention_count, None)
                        {
                            error!("Failed to prune backups: {}", e);
                        }
                    }
                    Err(e) => error!("Failed to create auto-backup: {}", e),
                }
            } else {
                // Determine if we need to prune anyway (e.g. retention count changed)
                // Just in case, run prune on startup to enforce policy
                if let Err(e) =
                    BackupManager::prune_backups(config.global.backup_retention_count, None)
                {
                    error!("Failed to prune backups: {}", e);
                }
            }
        }

        // Initialize SharedState
        let mut state = SharedState::new(config.clone(), debug_mode);
        if let Err(err) = state.start_daemon() {
            error!(error = ?err, "Failed to start preview daemon");
            state.status_message = Some(StatusMessage {
                text: format!("Failed to start daemon: {err}"),
                color: STATUS_STOPPED,
            });
        }
        let state = Arc::new(Mutex::new(state));
        let state_clone = state.clone();

        #[cfg(target_os = "linux")]
        let shutdown_signal = std::sync::Arc::new(tokio::sync::Notify::new());
        #[cfg(target_os = "linux")]
        let shutdown_clone = shutdown_signal.clone();
        #[cfg(target_os = "linux")]
        let update_signal = std::sync::Arc::new(tokio::sync::Notify::new());
        #[cfg(target_os = "linux")]
        let update_clone = update_signal.clone();
        #[cfg(target_os = "linux")]
        let tray_ready = Arc::new(AtomicBool::new(false));
        #[cfg(target_os = "linux")]
        let tray_ready_clone = tray_ready.clone();
        #[cfg(target_os = "linux")]
        let ctx = ctx.clone();

        #[cfg(target_os = "linux")]
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("Failed to build Tokio runtime for tray");

            runtime.block_on(async move {
                let is_flatpak = std::env::var("FLATPAK_ID").is_ok();
                let (watcher_reports, mut watcher) = watch::channel(TrayWatcher::default());
                let tray = AppTray {
                    state: state_clone,
                    ctx,
                    is_flatpak,
                    show_window_signal,
                    ready: tray_ready_clone.clone(),
                    watcher: watcher_reports,
                    last_menu: Mutex::default(),
                };

                let result = if is_flatpak {
                    info!("Running in Flatpak: spawning tray without D-Bus name");
                    tray.disable_dbus_name(true).spawn().await
                } else {
                    tray.spawn().await
                };

                match result {
                    Ok(handle) => {
                        debug!("Tray icon created via ksni/D-Bus");
                        let exists = tray_service_exists().await.unwrap_or_else(|error| {
                            warn!(%error, "Cannot check for the system tray; assuming it is there");
                            true
                        });
                        if !exists {
                            warn!("The system tray went away while the icon was being created");
                        } else if *watcher.borrow() == TrayWatcher::default() {
                            tray_ready_clone.store(true, Ordering::Release);
                        }
                        // Event loop for tray management
                        // We use select! to handle both shutdown and update requests
                        loop {
                            tokio::select! {
                                _ = shutdown_clone.notified() => {
                                    handle.shutdown().await;
                                    break;
                                }
                                _ = update_clone.notified() => {
                                    // Trigger menu refresh
                                    // KSNI's update method takes a closure to modify the service/icon,
                                    // but we just need it to trigger a "PropertiesChanged" signal or similar
                                    // to make the system tray re-read our menu structure.
                                    handle.update(|_| {}).await;
                                }
                                Ok(()) = watcher.changed() => {
                                    let returned = *watcher.borrow_and_update();
                                    if returned.online {
                                        // ksni answers after it has registered the icon again.
                                        handle.update(|_| {}).await;
                                        if *watcher.borrow() == returned {
                                            tray_ready_clone.store(true, Ordering::Release);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => {
                        error!(error = ?e, "Failed to create tray icon (D-Bus unavailable?)");
                    }
                }
            });
        });

        let behavior_settings_state =
            components::behavior_settings::BehaviorSettingsState::default();
        let hotkey_settings_state = components::hotkey_settings::HotkeySettingsState::default();
        let visual_settings_state = components::visual_settings::VisualSettingsState::default();

        let characters_state = components::characters::CharactersState::default();

        #[cfg(target_os = "linux")]
        let app = Self {
            state,
            shutdown_signal,
            update_signal,
            tray_ready,
            profile_selector: ProfileSelector::new(),
            behavior_settings_state,
            hotkey_settings_state,
            visual_settings_state,
            characters_state,
            sources_state: components::sources::SourcesTab::default(),
            active_tab: ManagerTab::Behavior,
            window_lifecycle,
        };

        #[cfg(not(target_os = "linux"))]
        let app = Self {
            state,
            profile_selector: ProfileSelector::new(),
            behavior_settings_state,
            hotkey_settings_state,
            visual_settings_state,
            characters_state,
            sources_state: components::sources::SourcesTab::default(),
            active_tab: ManagerTab::Behavior,
            window_lifecycle,
        };

        app
    }
}

impl ManagerApp {
    /// Cancel what the editors had pending for profiles that were replaced. Returns whether
    /// they were.
    fn reset_profile_editors(
        pending: &mut bool,
        characters: &mut components::characters::CharactersState,
        hotkeys: &mut components::hotkey_settings::HotkeySettingsState,
        visuals: &mut components::visual_settings::VisualSettingsState,
    ) -> bool {
        let replaced = std::mem::take(pending);
        if replaced {
            characters.reset();
            hotkeys.cancel_capture();
            visuals.cancel_pending();
        }
        replaced
    }

    fn reload_restored_config(
        state: &mut SharedState,
        behavior: &mut components::behavior_settings::BehaviorSettingsState,
        profile_selector: &mut ProfileSelector,
    ) {
        let was_stopped = state.daemon.is_none();
        let (text, color) = match profile_selector.reload_config(state) {
            Ok(()) => {
                // The reload restarts a running daemon if the restored settings differ.
                if was_stopped {
                    state.reload_daemon_config();
                }
                (
                    "Configuration restored and reloaded".to_string(),
                    COLOR_SUCCESS,
                )
            }
            Err(error) => (
                format!("Backup restored on disk, but reload failed: {error:#}"),
                COLOR_ERROR,
            ),
        };
        behavior.status_message = Some(text.clone());
        behavior.status_type = Some(color);
        state.config_status_message = Some(StatusMessage { text, color });
    }

    // Eframe still calls `logic` for repaint requests while the UI is hidden, so
    // daemon polling and viewport transitions remain here.
    fn update_logic(&mut self, ctx: &egui::Context) {
        let mut state_guard = match self.state.lock() {
            Ok(s) => s,
            Err(e) => {
                error!("Failed to lock shared state: {:?}", e);
                return;
            }
        };
        let state = &mut *state_guard;

        let old_profile_idx = state.selected_profile_idx;
        state.poll_daemon();

        #[cfg(target_os = "linux")]
        if state.selected_profile_idx != old_profile_idx {
            self.update_signal.notify_one();
        }

        // Read the native state used for lifecycle and geometry updates.
        let (is_minimized, inner_rect) = ctx.input(|input| {
            let viewport = input.viewport();
            (viewport.minimized.unwrap_or(false), viewport.inner_rect)
        });

        #[cfg(target_os = "linux")]
        let tray_ready = self.tray_ready.load(Ordering::Acquire);
        #[cfg(not(target_os = "linux"))]
        let tray_ready = false;

        self.window_lifecycle.update(
            ctx,
            WindowConditions {
                minimize_to_tray_enabled: state.config.global.minimize_to_tray,
                start_hidden_enabled: state.config.global.start_minimized_to_tray,
                tray_ready,
                is_minimized,
                now: Instant::now(),
            },
        );

        // Try to get window size from viewport inner_rect first, fall back to content_rect
        let (new_width, new_height) = if let Some(inner_rect) = inner_rect {
            (inner_rect.width() as u16, inner_rect.height() as u16)
        } else {
            // Fall back when native window geometry is unavailable.
            let content_rect = ctx.content_rect();
            (content_rect.width() as u16, content_rect.height() as u16)
        };

        // Update config if size changed (will be saved on exit)
        if new_width > 0
            && new_height > 0
            && (new_width != state.config.global.window_width
                || new_height != state.config.global.window_height)
        {
            state.config.global.window_width = new_width;
            state.config.global.window_height = new_height;
        }

        // Handle quit request from tray menu
        if state.should_quit {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }

        ctx.request_repaint_after(Duration::from_millis(DAEMON_CHECK_INTERVAL_MS));
    }
}

impl eframe::App for ManagerApp {
    /// Runs before `logic`, which may hide the window.
    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        let used = raw_input.events.iter().any(|event| {
            matches!(
                event,
                egui::Event::PointerButton { pressed: true, .. }
                    | egui::Event::Key { pressed: true, .. }
                    | egui::Event::MouseWheel { .. }
            )
        });
        if used {
            self.window_lifecycle.window_used();
        }
    }

    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.update_logic(ctx);
    }

    fn ui(&mut self, root_ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = root_ui.ctx().clone();

        let mut state_guard = match self.state.lock() {
            Ok(s) => s,
            Err(e) => {
                error!("Failed to lock shared state: {:?}", e);
                return;
            }
        };
        let state = &mut *state_guard;

        let mut action = ProfileAction::None;
        // The dialogs edit the profile list in place; keep it to undo a change that can't be saved.
        let before_dialog = self
            .profile_selector
            .dialog_open()
            .then(|| (state.config.clone(), state.selected_profile_idx));

        // Global Header Panel (Fixed at top)
        egui::Panel::top("global_header").show(root_ui, |ui| {
            action = components::header::render(
                &ctx,
                ui,
                state,
                &mut self.active_tab,
                &mut self.profile_selector,
                #[cfg(target_os = "linux")]
                &self.update_signal,
            );
        });

        // Handle Actions
        match action {
            ProfileAction::SwitchProfile(new_idx) => {
                if state.switch_profile(new_idx) {
                    #[cfg(target_os = "linux")]
                    self.update_signal.notify_one();
                }
            }
            ProfileAction::ProfileCreated
            | ProfileAction::ProfileDeleted
            | ProfileAction::ProfileUpdated => {
                let saved = match before_dialog {
                    Some((config, idx)) => state.commit_profile_change(config, idx),
                    None => state.save_config(SaveMode::Implicit),
                };
                if let Err(err) = saved {
                    error!(error = ?err, "Failed to save config after profile action");
                    state.status_message = Some(StatusMessage {
                        text: format!("Save failed: {err:#}"),
                        color: COLOR_ERROR,
                    });
                } else {
                    if action == ProfileAction::ProfileDeleted {
                        state.profile_editors_reload_pending = true;
                    }
                    state.reload_daemon_config();
                    #[cfg(target_os = "linux")]
                    self.update_signal.notify_one();
                }
            }
            ProfileAction::None => {}
        }

        // Cancel old profile targets before any tab can consume them, including hotkey captures.
        if Self::reset_profile_editors(
            &mut state.profile_editors_reload_pending,
            &mut self.characters_state,
            &mut self.hotkey_settings_state,
            &mut self.visual_settings_state,
        ) {
            // Discard and restore can replace the names without moving the selection.
            #[cfg(target_os = "linux")]
            self.update_signal.notify_one();
        }

        // Main Content Body
        egui::CentralPanel::default().show(root_ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                let current_profile = &mut state.config.profiles[state.selected_profile_idx];

                match self.active_tab {
                    ManagerTab::Behavior => {
                        use components::behavior_settings::BehaviorSettingsAction;
                        match components::behavior_settings::ui(
                            ui,
                            current_profile,
                            &mut state.config.global,
                            &mut self.behavior_settings_state,
                        ) {
                            BehaviorSettingsAction::SettingsChanged => {
                                state.settings_changed = true;
                                state.config_status_message = None;
                            }
                            BehaviorSettingsAction::RestoreTriggered => {
                                // Reload config from disk (disk was just updated by restore)
                                Self::reload_restored_config(
                                    state,
                                    &mut self.behavior_settings_state,
                                    &mut self.profile_selector,
                                );
                            }
                            BehaviorSettingsAction::None => {}
                        }
                    }
                    ManagerTab::Appearance => {
                        if components::visual_settings::ui(
                            ui,
                            current_profile,
                            &mut self.visual_settings_state,
                        ) {
                            state.settings_changed = true;
                            state.config_status_message = None;
                        }
                    }
                    ManagerTab::Hotkeys => {
                        if components::hotkey_settings::ui(
                            ui,
                            current_profile,
                            &mut self.hotkey_settings_state,
                        ) {
                            state.settings_changed = true;
                            state.config_status_message = None;
                        }
                    }
                    ManagerTab::Characters => {
                        if components::characters::ui(
                            ui,
                            current_profile,
                            &mut self.characters_state,
                            &mut self.hotkey_settings_state,
                        ) {
                            state.settings_changed = true;
                            state.config_status_message = None;
                        }
                    }
                    ManagerTab::Sources => {
                        if self.sources_state.ui(
                            ui,
                            current_profile,
                            &mut self.hotkey_settings_state,
                        ) {
                            state.settings_changed = true;
                            state.config_status_message = None;
                        }
                    }
                }
            });
        });
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if let Ok(mut state) = self.state.lock() {
            if let Err(err) = state.stop_daemon() {
                error!(error = ?err, "Failed to stop daemon during shutdown");
            }
            if let Err(err) = state.save_on_exit() {
                error!(error = ?err, "Failed to save configuration on exit");
            } else {
                info!("Configuration saved on exit");
            }
        }

        // Signal tray thread to shutdown
        #[cfg(target_os = "linux")]
        {
            self.shutdown_signal.notify_one();
            info!("Signaled tray thread to shutdown");
        }

        info!("Manager exiting");
    }
}

/// Shown instead of the Manager when its config directory cannot be taken.
struct StartupNotice {
    heading: &'static str,
    detail: String,
}

impl eframe::App for StartupNotice {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::CentralPanel::default().show(ui, |ui| {
            ui.heading(self.heading);
            ui.add_space(10.0);
            ui.add(
                egui::Label::new(self.detail.as_str())
                    .selectable(true)
                    .wrap(),
            );
            ui.add_space(10.0);
            if ui.button("Close").clicked() {
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            }
        });
    }
}

fn show_startup_notice(heading: &'static str, detail: String) {
    let options = NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([460.0, 160.0])
            .with_title("EVE Preview Manager"),
        ..Default::default()
    };
    if let Err(err) = eframe::run_native(
        "EVE Preview Manager",
        options,
        Box::new(move |_| Ok(Box::new(StartupNotice { heading, detail }))),
    ) {
        error!(error = %err, "Failed to show startup notice");
    }
}

pub fn run_manager(debug_mode: bool) -> Result<()> {
    // Take the config directory before loading, writing backups, starting the tray or the
    // daemon. The handle lives until this function returns, after the final save.
    let _instance = match super::instance_lock::acquire(&Config::path()) {
        Ok(lock) => lock,
        Err(super::instance_lock::AcquireError::AlreadyRunning(dir)) => {
            warn!(dir = %dir.display(), "Another Manager is already using this configuration");
            show_startup_notice(
                "EVE Preview Manager is already running",
                format!(
                    "Another Manager is using the configuration in {}. Use that Manager, or its tray icon if its window is hidden.",
                    dir.display()
                ),
            );
            return Ok(());
        }
        Err(super::instance_lock::AcquireError::Io(err)) => {
            show_startup_notice(
                "Unable to lock the configuration directory",
                format!("{err:#}"),
            );
            return Err(err);
        }
    };
    let config = Config::load();
    let (window_width, window_height) = match &config {
        Ok(config) => (
            config.global.window_width as f32,
            config.global.window_height as f32,
        ),
        Err(error) => {
            error!(error = %format!("{error:#}"), "Unable to load configuration");
            (640.0, 400.0)
        }
    };

    #[cfg(target_os = "linux")]
    let icon = match load_window_icon() {
        Ok(icon_data) => {
            debug!(
                "Loaded application icon ({} bytes, {}x{})",
                icon_data.rgba.len(),
                icon_data.width,
                icon_data.height
            );
            Some(icon_data)
        }
        Err(e) => {
            error!("Failed to load window icon: {}", e);
            None
        }
    };

    #[cfg(not(target_os = "linux"))]
    let icon = None;

    let mut viewport_builder = egui::ViewportBuilder::default()
        .with_inner_size([window_width, window_height])
        .with_title("EVE Preview Manager - v".to_string() + env!("CARGO_PKG_VERSION"));

    if let Some(icon_data) = icon {
        viewport_builder = viewport_builder.with_icon(icon_data);
    }

    let options = NativeOptions {
        viewport: viewport_builder,
        ..Default::default()
    };

    eframe::run_native(
        &format!("EVE Preview Manager - v{}", env!("CARGO_PKG_VERSION")),
        options,
        Box::new(move |cc| {
            let app = Application::start_with(
                &cc.egui_ctx,
                config,
                Config::path(),
                debug_mode,
                ManagerApp::new,
            );
            Ok(Box::new(app))
        }),
    )
    .map_err(|err| anyhow!("Failed to launch Manager: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::profile::Profile;
    use eframe::App as _;

    #[test]
    fn startup_recovery_retry_and_exit_preserve_files_without_starting_manager() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let backup = dir.path().join("backups/keep.tar.gz");
        std::fs::create_dir(backup.parent().unwrap()).unwrap();
        std::fs::write(&backup, b"backup").unwrap();
        let ctx = egui::Context::default();

        for bytes in [b"{broken".as_slice(), &[0xff, 0xfe]] {
            std::fs::write(&path, bytes).unwrap();
            let mut app = Application::start_with(
                &ctx,
                Config::load_from(&path),
                path.clone(),
                false,
                |_, _, _| panic!("failed load must not initialize Manager resources"),
            );
            assert!(matches!(app, Application::Recovery { .. }));
            for _ in 0..2 {
                app.retry_with(&ctx, |_, _, _| {
                    panic!("failed retry must not initialize Manager")
                });
                let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                    assert_eq!(app.recovery_ui(ui), RecoveryAction::None);
                });
                output.textures_delta.clear();
                assert!(!output.shapes.is_empty());
            }
            app.on_exit(None);
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
            assert_eq!(std::fs::read(&backup).unwrap(), b"backup");
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
        }

        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        let mut app = Application::start_with(
            &ctx,
            Config::load_from(&path),
            path.clone(),
            false,
            |_, _, _| panic!("read failure must enter recovery"),
        );
        assert!(matches!(app, Application::Recovery { .. }));
        std::fs::remove_dir(&path).unwrap();
        app.retry_with(&ctx, |_, _, _| {
            panic!("missing file during retry must not create defaults")
        });
        app.on_exit(None);
        assert!(!path.exists());
        assert_eq!(std::fs::read(&backup).unwrap(), b"backup");
    }

    /// Readable JSON that cannot run: no profile to show, or a selection naming none of them.
    /// The last three hold one profile called "old".
    fn unusable_configs() -> [String; 4] {
        let old = Profile::default_with_name("old".into(), String::new());
        [
            serde_json::json!({ "profiles": [] }),
            serde_json::json!({ "profiles": [old] }),
            serde_json::json!({ "global": { "selected_profile": "missing" }, "profiles": [old] }),
            serde_json::json!({ "global": { "selected_profile": "OLD" }, "profiles": [old] }),
        ]
        .map(|json| json.to_string())
    }

    #[test]
    fn unusable_configs_enter_recovery_and_block_reload_and_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let ctx = egui::Context::default();
        for json in unusable_configs() {
            std::fs::write(&path, &json).unwrap();
            let refuse = |_: &egui::Context, _, _| panic!("must not start the Manager: {json}");
            let mut app = Application::start_with(
                &ctx,
                Config::load_from(&path),
                path.clone(),
                false,
                refuse,
            );
            app.retry_with(&ctx, refuse);
            assert!(matches!(app, Application::Recovery { .. }), "{json}");
            app.on_exit(None);

            // A running Manager keeps its own configuration when the file becomes unusable.
            let mut state = SharedState::at_path(Config::default(), &path);
            assert!(state.discard_changes().is_err(), "{json}");
            assert!(state.save_config(SaveMode::Explicit).is_err(), "{json}");
            assert_eq!(state.config.profiles.len(), 1);
            assert_eq!(std::fs::read(&path).unwrap(), json.as_bytes());

            let unusable: Config = serde_json::from_str(&json).unwrap();
            assert!(unusable.save_to(&dir.path().join("other.json")).is_err());
        }

        // Omitted fields keep their defaults, and a matching selection loads.
        let [a, b] = ["a", "b"].map(|name| Profile::default_with_name(name.into(), String::new()));
        for json in [
            serde_json::json!({}),
            serde_json::json!({ "global": { "selected_profile": "b" }, "profiles": [a, b] }),
        ] {
            std::fs::write(&path, json.to_string()).unwrap();
            let config = Config::load_from(&path).unwrap();
            let state = SharedState::at_path(config, &path);
            assert_eq!(
                state.config.get_active_profile().unwrap().profile_name,
                state.config.profiles[state.selected_profile_idx].profile_name
            );
        }
    }

    #[test]
    fn recovery_offers_profiles_only_for_a_dangling_selection() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let ctx = egui::Context::default();
        let recover = |json: &str| {
            std::fs::write(&path, json).unwrap();
            Application::start_with(
                &ctx,
                Config::load_from(&path),
                path.clone(),
                false,
                |_, _, _| panic!("must enter recovery"),
            )
        };
        let offered = |app: &Application| match app {
            Application::Recovery { choices, .. } => choices.clone(),
            Application::Running(_) => panic!("expected recovery"),
        };
        let [empty, _, dangling, _] = unusable_configs();
        assert!(offered(&recover("{broken")).is_empty());
        assert!(offered(&recover(&empty)).is_empty());

        let mut app = recover(&dangling);
        assert_eq!(offered(&app), ["old"]);
        // A profile that vanished before the click is refused and leaves the file alone.
        app.use_profile_with(&ctx, "gone", |_, _, _| panic!("must stay in recovery"));
        assert_eq!(std::fs::read(&path).unwrap(), dangling.as_bytes());

        app.use_profile_with(&ctx, "old", |_, config, _| {
            assert_eq!(config.global.selected_profile, "old");
            test_app(config)
        });
        assert!(matches!(app, Application::Running(_)));
        assert_eq!(
            Config::read_from(&path).unwrap().global.selected_profile,
            "old"
        );
    }

    #[test]
    fn repaired_config_starts_manager_once_and_keeps_it_visible() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, b"{broken").unwrap();
        let ctx = egui::Context::default();
        let mut app = Application::start_with(
            &ctx,
            Config::load_from(&path),
            path.clone(),
            true,
            |_, _, _| panic!("failed load must enter recovery"),
        );
        let mut config = tray_config(StartupMode::HideWhenTrayReady);
        config.global.window_width = 812;
        config.global.window_height = 613;
        config.save_to(&path).unwrap();
        let repaired = std::fs::read(&path).unwrap();
        let starts = std::cell::Cell::new(0);
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            app.retry_with(ui.ctx(), |_, config, debug| {
                assert!(debug);
                starts.set(starts.get() + 1);
                test_app(config)
            });
        });
        output.textures_delta.clear();
        assert_eq!(starts.get(), 1);
        assert!(
            root_commands(&output)
                .contains(&egui::ViewportCommand::InnerSize(egui::vec2(812.0, 613.0)))
        );
        app.retry_with(&ctx, |_, _, _| {
            panic!("already running Manager must not be initialized again")
        });
        let Application::Running(manager) = &mut app else {
            panic!("expected running Manager");
        };
        assert_eq!(
            manager.state.lock().unwrap().config.global.window_width,
            812
        );
        #[cfg(target_os = "linux")]
        mark_tray_ready(manager);
        let output = run_logic(manager, false);
        assert!(!root_commands(&output).contains(&egui::ViewportCommand::Visible(false)));
        assert_eq!(std::fs::read(&path).unwrap(), repaired);
    }

    #[test]
    fn failed_restore_reload_keeps_runtime_and_exit_does_not_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, b"{broken").unwrap();
        let mut app = test_app(Config::default());
        let mut state = SharedState::at_path(Config::default(), &path);
        state.daemon_status = crate::manager::state::DaemonStatus::Running;
        state.settings_changed = true;
        let config_before = serde_json::to_value(&state.config).unwrap();
        let (sender, receiver) = ipc_channel::ipc::channel().unwrap();
        state.ipc_config_tx = Some(sender);

        ManagerApp::reload_restored_config(
            &mut state,
            &mut app.behavior_settings_state,
            &mut app.profile_selector,
        );

        assert_eq!(
            state.daemon_status,
            crate::manager::state::DaemonStatus::Running
        );
        assert!(state.ipc_config_tx.is_some());
        assert!(receiver.try_recv().is_err());
        assert_eq!(serde_json::to_value(&state.config).unwrap(), config_before);
        assert!(state.settings_changed);
        assert!(state.config_load_error.is_some());
        assert!(
            app.behavior_settings_state
                .status_message
                .as_ref()
                .unwrap()
                .contains("reload failed")
        );
        assert_eq!(app.behavior_settings_state.status_type, Some(COLOR_ERROR));
        app.state = Arc::new(Mutex::new(state));
        app.on_exit(None);
        assert_eq!(std::fs::read(&path).unwrap(), b"{broken");
    }

    #[test]
    fn idle_exit_keeps_newer_settings_and_writes_only_a_changed_window_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        Config::default().save_to(&path).unwrap();
        let exit_with = |width: u16| {
            let mut state = SharedState::at_path(Config::load_from(&path).unwrap(), &path);
            // Another writer saves a newer setting while this Manager sits idle.
            let mut newer = Config::read_from(&path).unwrap();
            newer.profiles[0].thumbnail_enabled = !newer.profiles[0].thumbnail_enabled;
            newer.save_to(&path).unwrap();
            state.config.global.window_width = width;
            let mut app = test_app(Config::default());
            app.state = Arc::new(Mutex::new(state));
            app.on_exit(None);
            newer
        };

        let newer = exit_with(Config::default().global.window_width + 50);
        let saved = Config::read_from(&path).unwrap();
        assert_eq!(
            saved.profiles[0].thumbnail_enabled,
            newer.profiles[0].thumbnail_enabled
        );
        assert_eq!(saved.global.window_width, newer.global.window_width + 50);

        // An unchanged size leaves the file's bytes alone.
        let width = saved.global.window_width;
        let state = SharedState::at_path(Config::load_from(&path).unwrap(), &path);
        let before = std::fs::read(&path).unwrap();
        let mut app = test_app(Config::default());
        app.state = Arc::new(Mutex::new(state));
        app.on_exit(None);
        assert_eq!(std::fs::read(&path).unwrap(), before);

        // A file that can no longer be read is never replaced from memory.
        for bytes in [None, Some(b"{broken".as_slice())] {
            let mut state = SharedState::at_path(Config::load_from(&path).unwrap(), &path);
            state.config.global.window_width = width + 1;
            match bytes {
                Some(bytes) => std::fs::write(&path, bytes).unwrap(),
                None => std::fs::remove_file(&path).unwrap(),
            }
            let mut app = test_app(Config::default());
            app.state = Arc::new(Mutex::new(state));
            app.on_exit(None);
            assert_eq!(std::fs::read(&path).ok().as_deref(), bytes);
            Config::default().save_to(&path).unwrap();
        }
    }

    #[test]
    fn idle_exit_keeps_new_pilots_without_saving_drags() {
        use crate::common::ipc::{DaemonMessage, ThumbnailSpatialUpdate};
        use crate::common::types::{Dimensions, Position, SourceIdentity};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut config = Config::default();
        config.profiles[0].thumbnail_auto_save_position = false;
        let size = Dimensions::new(240, 135);
        for name in ["Alice", "Carol"] {
            config.profiles[0].update_thumbnail_spatial(
                &SourceIdentity::eve(name),
                Position::new(10, 10),
                size,
            );
        }
        config.save_to(&path).unwrap();

        let mut state = SharedState::at_path(Config::load_from(&path).unwrap(), &path);
        // An unsaved drag of a saved pilot, and a pilot discovered since startup.
        let (sender, receiver) = std::sync::mpsc::channel();
        state.daemon_status_rx = Some(receiver);
        let updates = [("Alice", 500), ("Bob", 300)]
            .map(|(name, x)| {
                ThumbnailSpatialUpdate::new(SourceIdentity::eve(name), Position::new(x, 40), size)
            })
            .to_vec();
        sender
            .send(DaemonMessage::PositionsChanged { updates })
            .unwrap();
        state.poll_daemon();
        // Another writer changes a setting and deletes Carol while this Manager is idle.
        let mut newer = Config::read_from(&path).unwrap();
        newer.profiles[0].thumbnail_enabled = !newer.profiles[0].thumbnail_enabled;
        newer.profiles[0].character_thumbnails.remove("Carol");
        newer.save_to(&path).unwrap();

        let mut app = test_app(Config::default());
        app.state = Arc::new(Mutex::new(state));
        app.on_exit(None);

        let saved = &Config::read_from(&path).unwrap().profiles[0];
        let position = |name: &str| saved.character_thumbnails.get(name).map(|t| (t.x, t.y));
        assert_eq!(position("Alice"), Some((10, 10)));
        assert_eq!(position("Bob"), Some((300, 40)));
        assert_eq!(position("Carol"), None);
        assert_eq!(saved.thumbnail_enabled, newer.profiles[0].thumbnail_enabled);
    }

    fn test_app(config: Config) -> ManagerApp {
        let startup_mode = window_startup_mode(&config);

        ManagerApp {
            state: Arc::new(Mutex::new(SharedState::new(config, false))),
            profile_selector: ProfileSelector::new(),
            behavior_settings_state: components::behavior_settings::BehaviorSettingsState::default(
            ),
            hotkey_settings_state: components::hotkey_settings::HotkeySettingsState::default(),
            visual_settings_state: components::visual_settings::VisualSettingsState::default(),
            characters_state: components::characters::CharactersState::default(),
            sources_state: components::sources::SourcesTab::default(),
            #[cfg(target_os = "linux")]
            shutdown_signal: Arc::new(tokio::sync::Notify::new()),
            #[cfg(target_os = "linux")]
            update_signal: Arc::new(tokio::sync::Notify::new()),
            #[cfg(target_os = "linux")]
            tray_ready: Arc::new(AtomicBool::new(false)),
            active_tab: ManagerTab::Behavior,
            window_lifecycle: WindowLifecycle::new(startup_mode),
        }
    }

    fn run_logic(app: &mut ManagerApp, is_minimized: bool) -> egui::FullOutput {
        let mut raw_input = egui::RawInput::default();
        raw_input
            .viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .minimized = Some(is_minimized);

        let ctx = egui::Context::default();
        // Test lifecycle commands without egui's automatic window-theme command.
        ctx.options_mut(|options| options.sync_window_theme = false);
        let mut output = ctx.run_ui(raw_input, |ui| {
            app.update_logic(ui.ctx());
        });
        // Headless tests have no renderer to consume texture updates.
        output.textures_delta.clear();
        output
    }

    fn root_commands(output: &egui::FullOutput) -> &[egui::ViewportCommand] {
        &output
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .expect("root viewport output should always exist")
            .commands
    }

    fn tray_config(startup_mode: StartupMode) -> Config {
        let mut config = Config::default();
        config.global.minimize_to_tray = true;
        config.global.start_minimized_to_tray = startup_mode == StartupMode::HideWhenTrayReady;
        config
    }

    #[cfg(target_os = "linux")]
    fn mark_tray_ready(app: &ManagerApp) {
        app.tray_ready.store(true, Ordering::Release);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn minimized_window_hides_when_tray_is_ready() {
        let mut app = test_app(tray_config(StartupMode::Show));
        mark_tray_ready(&app);

        let output = run_logic(&mut app, true);

        assert_eq!(
            root_commands(&output),
            &[
                egui::ViewportCommand::Minimized(false),
                egui::ViewportCommand::Visible(false),
            ]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn minimized_window_stays_minimized_when_tray_is_unavailable() {
        let mut app = test_app(tray_config(StartupMode::Show));

        let output = run_logic(&mut app, true);

        assert!(root_commands(&output).is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn startup_hide_waits_until_tray_is_ready() {
        let mut app = test_app(tray_config(StartupMode::HideWhenTrayReady));

        let waiting_output = run_logic(&mut app, false);
        assert!(root_commands(&waiting_output).is_empty());

        mark_tray_ready(&app);
        let ready_output = run_logic(&mut app, false);
        assert_eq!(
            root_commands(&ready_output),
            &[
                egui::ViewportCommand::Minimized(false),
                egui::ViewportCommand::Visible(false),
            ]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn disabling_either_setting_cancels_pending_startup_hide() {
        for disable_minimize_to_tray in [false, true] {
            let mut app = test_app(tray_config(StartupMode::HideWhenTrayReady));
            {
                let mut state = app
                    .state
                    .lock()
                    .expect("test shared state lock should not be poisoned");
                if disable_minimize_to_tray {
                    state.config.global.minimize_to_tray = false;
                } else {
                    state.config.global.start_minimized_to_tray = false;
                }
            }

            let _ = run_logic(&mut app, false);

            {
                let mut state = app
                    .state
                    .lock()
                    .expect("test shared state lock should not be poisoned");
                state.config.global.minimize_to_tray = true;
                state.config.global.start_minimized_to_tray = true;
            }
            mark_tray_ready(&app);

            let output = run_logic(&mut app, false);
            assert!(root_commands(&output).is_empty());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn tray_show_request_overrides_pending_startup_hide() {
        let mut app = test_app(tray_config(StartupMode::HideWhenTrayReady));
        app.window_lifecycle.show_signal().request();

        let output = run_logic(&mut app, true);

        assert_eq!(
            root_commands(&output),
            &[
                egui::ViewportCommand::Minimized(false),
                egui::ViewportCommand::Visible(true),
                egui::ViewportCommand::Focus,
            ]
        );

        let stale_minimized_output = run_logic(&mut app, true);
        assert!(root_commands(&stale_minimized_output).is_empty());

        let next_output = run_logic(&mut app, false);
        assert!(root_commands(&next_output).is_empty());

        mark_tray_ready(&app);
        let ready_output = run_logic(&mut app, false);
        assert!(root_commands(&ready_output).is_empty());
    }

    #[test]
    fn logic_handles_tray_quit_without_rendering_ui() {
        let mut app = test_app(Config::default());
        app.state
            .lock()
            .expect("test shared state lock should not be poisoned")
            .should_quit = true;

        let output = run_logic(&mut app, false);
        let close_requested = root_commands(&output).contains(&egui::ViewportCommand::Close);
        assert!(close_requested, "logic should process a tray quit request");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn logic_handles_tray_quit_while_hidden_to_tray() {
        let mut app = test_app(tray_config(StartupMode::Show));
        mark_tray_ready(&app);
        let hide_output = run_logic(&mut app, true);
        assert!(root_commands(&hide_output).contains(&egui::ViewportCommand::Visible(false)));

        app.state
            .lock()
            .expect("test shared state lock should not be poisoned")
            .should_quit = true;

        let output = run_logic(&mut app, false);

        assert!(root_commands(&output).contains(&egui::ViewportCommand::Close));
    }
    #[test]
    fn profile_reload_cancels_pending_hotkey_targets_before_other_tabs_render() {
        for custom_rule in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.json");
            let saved = Config::default();
            saved.save_to(&path).unwrap();
            let mut state = SharedState::at_path(saved, &path);
            let mut characters = components::characters::CharactersState::new();
            let (mut hotkeys, cancelled) =
                components::hotkey_settings::HotkeySettingsState::pending_capture_for_test(
                    custom_rule,
                );
            let mut visuals = components::visual_settings::VisualSettingsState::default();
            assert!(hotkeys.is_dialog_open());
            std::fs::write(&path, b"{broken").unwrap();
            assert!(ProfileSelector::new().reload_config(&mut state).is_err());
            assert!(!ManagerApp::reset_profile_editors(
                &mut state.profile_editors_reload_pending,
                &mut characters,
                &mut hotkeys,
                &mut visuals,
            ));
            assert!(
                hotkeys.is_dialog_open(),
                "failed reload must retain the pending capture"
            );
            assert!(cancelled.try_recv().is_err());
            state.config.save_to(&path).unwrap();
            ProfileSelector::new().reload_config(&mut state).unwrap();
            assert!(ManagerApp::reset_profile_editors(
                &mut state.profile_editors_reload_pending,
                &mut characters,
                &mut hotkeys,
                &mut visuals,
            ));
            assert!(!hotkeys.is_dialog_open());
            assert!(cancelled.try_recv().is_ok());
            assert!(!state.profile_editors_reload_pending);
        }
    }

    #[test]
    fn replaced_profiles_cancel_pending_appearance_changes() {
        use crate::common::types::{CharacterSettings, Position};
        use components::visual_settings::{self, VisualSettingsState};
        let labels = ["Yes, Resize All", "Yes, Reset Locations"];
        for replaced in [false, true] {
            let mut profile = Profile::default_with_name("New".into(), String::new());
            profile
                .character_thumbnails
                .insert("Alice".into(), CharacterSettings::new(10, 20, 300, 200));
            let (mut visuals, picked, cancelled) = VisualSettingsState::pending_for_test();
            let mut pending = replaced;
            assert_eq!(
                ManagerApp::reset_profile_editors(
                    &mut pending,
                    &mut components::characters::CharactersState::new(),
                    &mut components::hotkey_settings::HotkeySettingsState::new(),
                    &mut visuals,
                ),
                replaced
            );
            assert_eq!(cancelled.try_recv().is_ok(), replaced);
            // The click can already be on its way when the profile changes.
            let result =
                crate::manager::key_capture::PositionPickResult::Picked(Position::new(7, 8));
            assert_eq!(picked.send(result).is_err(), replaced);

            let before = profile.clone();
            let ctx = egui::Context::default();
            // A window only measures itself in its first frame.
            let [_, output] = [(); 2].map(|()| {
                let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                    visual_settings::ui(ui, &mut profile, &mut visuals);
                });
                output.textures_delta.clear();
                output
            });
            assert_eq!(profile == before, replaced);
            for label in labels {
                let shown = output.shapes.iter().any(|shape| {
                    matches!(&shape.shape, egui::epaint::Shape::Text(text) if text.galley.text() == label)
                });
                assert_eq!(shown, !replaced, "{label}");
            }
        }
    }

    #[test]
    fn config_reload_cancels_pending_group_operations_only_after_success() {
        for readable in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.json");
            let mut saved = Config::default();
            saved.profiles[0].cycle_groups[0].name = "Restored group".into();
            saved.save_to(&path).unwrap();
            if !readable {
                std::fs::write(&path, b"{broken").unwrap();
            }
            let mut shared = SharedState::at_path(Config::default(), &path);
            let mut editor = components::characters::CharactersState::new();
            editor.show_add_characters_popup = true;
            editor.character_selections.insert(
                crate::config::profile::CycleSlot::Eve("Old profile character".into()),
                true,
            );
            editor.renaming_group_idx = Some(0);
            editor.rename_buffer = "Stale draft".into();
            editor.rename_error = Some("Old error".into());
            assert_eq!(
                ProfileSelector::new().reload_config(&mut shared).is_ok(),
                readable
            );
            let mut hotkeys = components::hotkey_settings::HotkeySettingsState::new();
            ManagerApp::reset_profile_editors(
                &mut shared.profile_editors_reload_pending,
                &mut editor,
                &mut hotkeys,
                &mut components::visual_settings::VisualSettingsState::default(),
            );
            let ctx = egui::Context::default();
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                components::characters::ui(
                    ui,
                    &mut shared.config.profiles[0],
                    &mut editor,
                    &mut hotkeys,
                );
            });
            output.textures_delta.clear();
            if readable {
                assert!(!editor.show_add_characters_popup);
                assert!(editor.character_selections.is_empty());
                assert!(
                    shared.config.profiles[0].cycle_groups[0]
                        .cycle_list
                        .is_empty()
                );
                assert!(
                    editor.renaming_group_idx.is_none(),
                    "successful reload must cancel the old rename target"
                );
                assert!(editor.rename_buffer.is_empty() && editor.rename_error.is_none());
                assert_eq!(
                    shared.config.profiles[0].cycle_groups[0].name,
                    "Restored group"
                );
            } else {
                assert!(editor.show_add_characters_popup);
                assert_eq!(editor.character_selections.len(), 1);
                assert_eq!(editor.renaming_group_idx, Some(0));
                assert_eq!(editor.rename_buffer, "Stale draft");
                assert_eq!(editor.rename_error.as_deref(), Some("Old error"));
            }
        }
    }
}

/// Runs the built Manager and its real daemon on an isolated X server.
///
/// ```sh
/// cargo build --locked --all-features
/// xvfb-run -a -s "-screen 0 1280x800x24 -nolisten tcp -noreset" \
///   env EPM_X11_TESTS=1 EPM_TEST_BINARY="$PWD/target/debug/eve-preview-manager" timeout 180s \
///   cargo test --locked --all-features real_processes -- --ignored --test-threads=1
/// ```
#[cfg(test)]
mod real_processes {
    use super::*;
    use std::path::PathBuf;
    use std::process::{Child, Command, ExitStatus};
    use std::time::{Duration, Instant};
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::{
        AtomEnum, ClientMessageEvent, ConnectionExt as _, CreateWindowAux, EventMask, PropMode,
        Window, WindowClass,
    };
    use x11rb::rust_connection::RustConnection;
    use x11rb::wrapper::ConnectionExt as _;

    /// The X server and the directories that every process of one test shares.
    struct Desktop {
        binary: PathBuf,
        dir: tempfile::TempDir,
        conn: RustConnection,
        root: Window,
    }

    impl Desktop {
        /// `None` when no built binary was supplied, as in the general display test run.
        fn new() -> Option<Self> {
            let binary = std::env::var_os("EPM_TEST_BINARY")?.into();
            assert_eq!(std::env::var("EPM_X11_TESTS").as_deref(), Ok("1"));
            let (conn, screen) = x11rb::connect(None).expect("connect to isolated Xvfb");
            let root = conn.setup().roots[screen].root;
            let desktop = Self {
                binary,
                dir: tempfile::tempdir().unwrap(),
                conn,
                root,
            };
            assert_eq!(
                desktop.windows_in(root, "_NET_CLIENT_LIST"),
                None,
                "this X server has a window manager; these tests need an isolated one"
            );
            for name in ["home", "run", "tmp", "config"] {
                std::fs::create_dir(desktop.dir.path().join(name)).unwrap();
            }
            Some(desktop)
        }

        fn atom(&self, name: &str) -> u32 {
            let cookie = self.conn.intern_atom(false, name.as_bytes()).unwrap();
            cookie.reply().unwrap().atom
        }

        /// A 32-bit property, or `None` when the window lacks it or is gone.
        fn windows_in(&self, window: Window, property: &str) -> Option<Vec<u32>> {
            let property = self.atom(property);
            let cookie = self
                .conn
                .get_property(false, window, property, AtomEnum::ANY, 0, 64)
                .unwrap();
            Some(cookie.reply().ok()?.value32()?.collect())
        }

        /// Stand in for the window manager's list of application windows.
        fn publish_clients(&self, clients: &[Window]) {
            let list = self.atom("_NET_CLIENT_LIST");
            self.conn
                .change_property32(
                    PropMode::REPLACE,
                    self.root,
                    list,
                    AtomEnum::WINDOW,
                    clients,
                )
                .unwrap()
                .check()
                .unwrap();
        }

        fn eve_client(&self, pilot: &str) -> Window {
            let window = self.conn.generate_id().unwrap();
            let aux = CreateWindowAux::new();
            let class = WindowClass::INPUT_OUTPUT;
            self.conn
                .create_window(0, window, self.root, 0, 0, 500, 400, 0, class, 0, &aux)
                .unwrap()
                .check()
                .unwrap();
            for (property, value) in [
                (AtomEnum::WM_NAME, format!("EVE - {pilot}")),
                (AtomEnum::WM_CLASS, "instance\0eve\0".to_string()),
            ] {
                self.conn
                    .change_property8(
                        PropMode::REPLACE,
                        window,
                        property,
                        AtomEnum::STRING,
                        value.as_bytes(),
                    )
                    .unwrap()
                    .check()
                    .unwrap();
            }
            self.conn.map_window(window).unwrap().check().unwrap();
            window
        }

        fn config_path(&self) -> PathBuf {
            self.dir.path().join("config/config.json")
        }

        fn has_saved_pilot(&self, pilot: &str) -> Option<()> {
            let config = Config::read_from(&self.config_path()).ok()?;
            config.profiles[0]
                .character_thumbnails
                .contains_key(pilot)
                .then_some(())
        }

        fn launch(&self, name: &str) -> Manager {
            let dir = self.dir.path();
            let log = dir.join(name);
            let output = std::fs::File::create(&log).unwrap();
            let child = Command::new(&self.binary)
                .env("HOME", dir.join("home"))
                .env("XDG_CONFIG_HOME", dir.join("home"))
                .env("XDG_RUNTIME_DIR", dir.join("run"))
                .env("TMPDIR", dir.join("tmp"))
                .env("EVE_PREVIEW_MANAGER_CONFIG_DIR", dir.join("config"))
                // No bus, so the tray cannot reach the desktop running the tests.
                .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
                .env("NO_COLOR", "1")
                .env_remove("WAYLAND_DISPLAY")
                .env_remove("FLATPAK_ID")
                .env_remove("RUST_LOG")
                .stdout(output.try_clone().unwrap())
                .stderr(output)
                .spawn()
                .unwrap();
            Manager { child, log }
        }

        fn window_of(&self, manager: &Manager) -> Window {
            manager.wait_for("its window", || {
                let tree = self.conn.query_tree(self.root).unwrap().reply().unwrap();
                tree.children.into_iter().find(|window| {
                    self.windows_in(*window, "_NET_WM_PID") == Some(vec![manager.child.id()])
                        && self.windows_in(*window, "WM_PROTOCOLS").is_some()
                })
            })
        }

        /// Close the window as a user would and return how the process ended.
        fn close(&self, manager: &mut Manager) -> ExitStatus {
            let window = self.window_of(manager);
            let message = ClientMessageEvent::new(
                32,
                window,
                self.atom("WM_PROTOCOLS"),
                [self.atom("WM_DELETE_WINDOW"), 0, 0, 0, 0],
            );
            self.conn
                .send_event(false, window, EventMask::NO_EVENT, message)
                .unwrap()
                .check()
                .unwrap();
            let deadline = Instant::now() + LIMIT;
            loop {
                if let Some(status) = manager.child.try_wait().unwrap() {
                    return status;
                }
                assert!(Instant::now() < deadline, "no exit\n{}", manager.log());
                std::thread::sleep(POLL);
            }
        }

        fn leftover_endpoints(&self) -> usize {
            let entries = std::fs::read_dir(self.dir.path().join("tmp")).unwrap();
            entries.count()
        }
    }

    impl Drop for Desktop {
        fn drop(&mut self) {
            let list = self.atom("_NET_CLIENT_LIST");
            let _ = self.conn.delete_property(self.root, list);
            let _ = self.conn.flush();
        }
    }

    const LIMIT: Duration = Duration::from_secs(20);
    const POLL: Duration = Duration::from_millis(25);

    struct Manager {
        child: Child,
        log: PathBuf,
    }

    impl Manager {
        fn log(&self) -> String {
            std::fs::read_to_string(&self.log).unwrap_or_default()
        }

        fn wait_for<T>(&self, what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
            let deadline = Instant::now() + LIMIT;
            loop {
                if let Some(found) = probe() {
                    return found;
                }
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for {what}\n{}",
                    self.log()
                );
                std::thread::sleep(POLL);
            }
        }

        /// Its child processes, including any that exited and were not reaped.
        fn children(&self) -> Vec<u32> {
            let parent = self.child.id().to_string();
            std::fs::read_dir("/proc")
                .unwrap()
                .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
                .filter(|pid: &u32| {
                    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
                        // pid (name) state parent ...; the name may contain anything.
                        let fields = stat.rsplit(')').next().unwrap_or_default();
                        fields.split_whitespace().nth(1) == Some(parent.as_str())
                    })
                })
                .collect()
        }
    }

    impl Drop for Manager {
        /// Only a failing test gets here with a live process. Its daemon loses the IPC channel
        /// and exits by itself.
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    #[test]
    #[ignore = "requires isolated Xvfb, EPM_X11_TESTS=1 and EPM_TEST_BINARY"]
    fn sources_are_saved_and_a_second_launch_and_an_outside_edit_survive_the_exit() {
        let Some(desktop) = Desktop::new() else {
            return;
        };
        let before = desktop.eve_client("Before");
        desktop.publish_clients(&[before]);
        let mut manager = desktop.launch("first.log");
        manager.wait_for("the pilot that was already open", || {
            desktop.has_saved_pilot("Before")
        });
        manager.wait_for("the daemon to be ready", || {
            manager.log().contains("Daemon is ready").then_some(())
        });
        let after = desktop.eve_client("After");
        desktop.publish_clients(&[before, after]);
        manager.wait_for("the pilot that opened later", || {
            desktop.has_saved_pilot("After")
        });
        let daemon = manager.children();
        assert_eq!(daemon.len(), 1, "{}", manager.log());

        let mut second = desktop.launch("second.log");
        desktop.window_of(&second);
        assert!(second.children().is_empty(), "{}", second.log());
        assert!(desktop.close(&mut second).success(), "{}", second.log());
        assert_eq!(manager.children(), daemon, "{}", manager.log());

        let mut edited = Config::read_from(&desktop.config_path()).unwrap();
        edited.profiles[0].profile_description = "edited elsewhere".into();
        edited.save_to(&desktop.config_path()).unwrap();

        assert!(desktop.close(&mut manager).success(), "{}", manager.log());
        assert!(!std::path::Path::new(&format!("/proc/{}", daemon[0])).exists());
        assert_eq!(desktop.leftover_endpoints(), 0);
        let saved = Config::read_from(&desktop.config_path()).unwrap();
        assert_eq!(saved.profiles, edited.profiles);
    }

    #[test]
    #[ignore = "requires isolated Xvfb, EPM_X11_TESTS=1 and EPM_TEST_BINARY"]
    fn a_daemon_that_cannot_start_is_reported_as_a_failure_and_reaped() {
        let Some(desktop) = Desktop::new() else {
            return;
        };
        // Without a window manager the daemon has no list of clients to read.
        let mut manager = desktop.launch("manager.log");
        manager.wait_for("the failure report", || {
            let log = manager.log();
            (log.contains("Daemon exited unexpectedly") && log.contains("exit=Some(1)"))
                .then_some(())
        });
        let reason = "Daemon Error: The daemon failed: Failed to get initial list";
        manager.wait_for("the reason", || {
            manager.log().contains(reason).then_some(())
        });
        assert!(manager.children().is_empty(), "{}", manager.log());
        assert!(desktop.close(&mut manager).success(), "{}", manager.log());
        assert_eq!(desktop.leftover_endpoints(), 0);
    }
}
