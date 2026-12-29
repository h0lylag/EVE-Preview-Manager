//! Application manager - primary interface for configuration and daemon control

use std::cell::OnceCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use eframe::{NativeOptions, egui};
use ksni::TrayMethods;
use tokio::sync::watch;
use tracing::{debug, error, info, warn};

use super::components;
use crate::common::constants::manager_ui::*;
use crate::config::backup::BackupManager;
use crate::config::profile::{Config, HideInTray};
use crate::manager::components::profile_selector::ProfileSelector;
use crate::manager::components::tray::AppTray;
use crate::manager::native_window::NativeWindow;
use crate::manager::state::{ManagerTab, SharedState, StatusMessage};
use crate::manager::utils::load_window_icon;
use crate::manager::window_lifecycle::{
    StartupMode, WindowAction, WindowConditions, WindowLifecycle,
};

struct ManagerApp {
    state: Arc<Mutex<SharedState>>,

    // UI-only state (doesn't need to be shared deeply)
    profile_selector: ProfileSelector,
    behavior_settings_state: components::behavior_settings::BehaviorSettingsState,
    hotkey_settings_state: components::hotkey_settings::HotkeySettingsState,
    visual_settings_state: components::visual_settings::VisualSettingsState,
    characters_state: components::characters::CharactersState,
    sources_state: components::sources::SourcesTab,
    shutdown_signal: std::sync::Arc<tokio::sync::Notify>,
    update_signal: std::sync::Arc<tokio::sync::Notify>,
    tray_ready: Arc<AtomicBool>,

    active_tab: ManagerTab,
    window_lifecycle: WindowLifecycle,
    /// Opened with the first frame. Empty if that failed.
    native_window: OnceCell<Option<NativeWindow>>,
}

/// Recovery owns no Manager resources, so closing it cannot save configuration.
enum Application {
    Recovery {
        path: std::path::PathBuf,
        error: String,
        debug_mode: bool,
    },
    Running(Box<ManagerApp>),
}

impl Application {
    fn recovery_ui(&mut self, ui: &mut egui::Ui) -> bool {
        let Self::Recovery { path, error, .. } = self else {
            return false;
        };
        let mut retry = false;
        egui::CentralPanel::default().show(ui, |ui| {
            ui.heading("Unable to load configuration");
            ui.label("Repair or restore the configuration file, then click Retry. No settings will be saved while this window is open.");
            ui.add_space(10.0);
            ui.add(egui::Label::new(path.display().to_string()).selectable(true).wrap());
            egui::ScrollArea::vertical().max_height(240.0).show(ui, |ui| {
                ui.add(egui::Label::new(error.as_str()).selectable(true).wrap());
            });
            ui.horizontal(|ui| {
                retry = ui.button("Retry").clicked();
                if ui.button("Quit").clicked() {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
        });
        retry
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
            Self::Recovery { .. } => {
                if self.recovery_ui(ui) {
                    self.retry_with(ui.ctx(), ManagerApp::new);
                }
            }
        }
    }

    fn on_exit(&mut self, gl: Option<&eframe::glow::Context>) {
        if let Self::Running(manager) = self {
            manager.on_exit(gl);
        }
    }
}

/// winit has to know whether the window is visible, so eframe does the showing and hiding itself.
fn apply_window_action(
    ctx: &egui::Context,
    window: Option<&mut NativeWindow>,
    action: WindowAction,
) {
    let told = window.is_some_and(|window| {
        let result = match action {
            WindowAction::HideToTray => window.hide(),
            WindowAction::Show => window.restore_place(),
            WindowAction::Activate => window.activate(),
        };
        result
            .inspect_err(|error| warn!(%error, ?action, "Failed to ask the window manager"))
            .is_ok()
    });
    match action {
        WindowAction::HideToTray => ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false)),
        WindowAction::Show => ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true)),
        WindowAction::Activate if told => {}
        WindowAction::Activate => {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
    }
}

fn window_startup_mode(config: &Config) -> StartupMode {
    if config.global.hide_in_tray != HideInTray::Never && config.global.start_minimized_to_tray {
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

        let shutdown_signal = std::sync::Arc::new(tokio::sync::Notify::new());
        let shutdown_clone = shutdown_signal.clone();
        let update_signal = std::sync::Arc::new(tokio::sync::Notify::new());
        let update_clone = update_signal.clone();
        let tray_ready = Arc::new(AtomicBool::new(false));
        let tray_ready_clone = tray_ready.clone();
        let ctx = ctx.clone();

        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("Failed to build Tokio runtime for tray");

            runtime.block_on(async move {
                let is_flatpak = std::env::var("FLATPAK_ID").is_ok();
                // True until ksni says otherwise, which it does while it creates the icon.
                let (tray_online, mut online) = watch::channel(true);
                let tray = AppTray {
                    state: state_clone,
                    ctx,
                    is_flatpak,
                    show_window_signal,
                    ready: tray_ready_clone.clone(),
                    online: tray_online,
                };

                if is_flatpak {
                    debug!("Running in Flatpak: spawning tray without D-Bus name");
                }
                // At login EPM may start before the desktop's tray. ksni then reports the tray as
                // offline and adds the icon once there is one, instead of giving up.
                let result = tray
                    .disable_dbus_name(is_flatpak)
                    .assume_sni_available(true)
                    .spawn()
                    .await;

                match result {
                    Ok(handle) => {
                        debug!("Tray icon created via ksni/D-Bus");
                        let available = *online.borrow_and_update();
                        tray_ready_clone.store(available, Ordering::Release);
                        // Event loop for tray management
                        // We use select! to handle both shutdown and update requests
                        loop {
                            tokio::select! {
                                _ = shutdown_clone.notified() => {
                                    handle.shutdown().await;
                                    break;
                                }
                                _ = update_clone.notified() => {
                                    // Refresh the menu after a profile change.
                                    handle.update(|_| {}).await;
                                }
                                Ok(()) = online.changed() => {
                                    if *online.borrow_and_update() {
                                        // ksni answers after it has registered the icon again.
                                        handle.update(|_| {}).await;
                                        let available = *online.borrow();
                                        tray_ready_clone.store(available, Ordering::Release);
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

        Self {
            state,
            shutdown_signal,
            update_signal,
            tray_ready,
            profile_selector: ProfileSelector::default(),
            behavior_settings_state,
            hotkey_settings_state,
            visual_settings_state,
            characters_state,
            sources_state: components::sources::SourcesTab::default(),
            active_tab: ManagerTab::Behavior,
            window_lifecycle,
            native_window: OnceCell::new(),
        }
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

        let old_profile_idx = state.config.active_profile_idx();
        state.poll_daemon();

        if state.config.active_profile_idx() != old_profile_idx {
            self.update_signal.notify_one();
        }

        // Read the native state used for lifecycle and geometry updates.
        let (is_minimized, close_requested, inner_rect) = ctx.input(|input| {
            let viewport = input.viewport();
            (
                viewport.minimized.unwrap_or(false),
                viewport.close_requested(),
                viewport.inner_rect,
            )
        });

        let tray_ready = self.tray_ready.load(Ordering::Acquire);

        // The tray's Quit closes the window too, and must end EPM.
        let close_requested = close_requested && !state.should_quit;
        let native_window = self.native_window.get_mut().and_then(Option::as_mut);
        let is_mapped = native_window
            .as_ref()
            .is_none_or(|window| window.is_mapped().unwrap_or(true));

        let conditions = WindowConditions {
            hide_in_tray: state.config.global.hide_in_tray,
            start_hidden_enabled: state.config.global.start_minimized_to_tray,
            tray_ready,
            is_minimized,
            is_mapped,
            close_requested,
            now: Instant::now(),
        };
        if conditions.closes_to_tray() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        }
        if let Some(action) = self.window_lifecycle.update(conditions) {
            apply_window_action(ctx, native_window, action);
        }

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

    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        self.native_window.get_or_init(|| {
            NativeWindow::new(frame)
                .inspect_err(|error| error!(%error, "The window cannot use the system tray fully"))
                .ok()
        });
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

        // Global Header Panel (Fixed at top)
        egui::Panel::top("global_header").show(root_ui, |ui| {
            components::header::render(
                &ctx,
                ui,
                state,
                &mut self.active_tab,
                &mut self.profile_selector,
                &self.update_signal,
            );
        });

        // Cancel old profile targets before any tab can consume them, including hotkey captures.
        if Self::reset_profile_editors(
            &mut state.profile_editors_reload_pending,
            &mut self.characters_state,
            &mut self.hotkey_settings_state,
            &mut self.visual_settings_state,
        ) {
            // Discard and restore can replace the names without moving the selection.
            self.update_signal.notify_one();
        }

        // Main Content Body
        egui::CentralPanel::default().show(root_ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                let active = state.config.active_profile_idx();
                let current_profile = &mut state.config.profiles[active];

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

        self.shutdown_signal.notify_one();
        debug!("Signaled tray thread to shutdown");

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
mod tests;

#[cfg(test)]
mod real_processes;
