use super::*;
use crate::config::profile::Profile;
use crate::manager::state::core::SaveMode;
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
                assert!(!app.recovery_ui(ui));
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

#[test]
fn a_config_without_profiles_enters_recovery_and_blocks_reload_and_save() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let json = r#"{ "profiles": [] }"#;
    std::fs::write(&path, json).unwrap();
    let ctx = egui::Context::default();
    let refuse = |_: &egui::Context, _, _| panic!("must not start the Manager");
    let mut app =
        Application::start_with(&ctx, Config::load_from(&path), path.clone(), false, refuse);
    app.retry_with(&ctx, refuse);
    assert!(matches!(app, Application::Recovery { .. }));
    app.on_exit(None);

    // A running Manager keeps its own configuration when the file becomes unusable.
    let mut state = SharedState::at_path(Config::default(), &path);
    assert!(state.discard_changes().is_err());
    assert!(state.save_config(SaveMode::Explicit).is_err());
    assert_eq!(state.config.profiles.len(), 1);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), json);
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
    // Another writer changes the file while this Manager sits idle.
    let exit_after = |width: u16, newer: Option<&[u8]>| {
        Config::default().save_to(&path).unwrap();
        let mut state = SharedState::at_path(Config::default(), &path);
        state.config.global.window_width = width;
        match newer {
            Some(bytes) => std::fs::write(&path, bytes).unwrap(),
            None => std::fs::remove_file(&path).unwrap(),
        }
        let mut app = test_app(Config::default());
        app.state = Arc::new(Mutex::new(state));
        app.on_exit(None);
        std::fs::read(&path).ok()
    };
    let mut newer = Config::default();
    let width = newer.global.window_width;
    newer.profiles[0].thumbnail_enabled = !newer.profiles[0].thumbnail_enabled;
    let json = serde_json::to_vec(&newer).unwrap();

    assert_eq!(exit_after(width, Some(&json)), Some(json.clone()));
    exit_after(width + 50, Some(&json));
    let saved = Config::read_from(&path).unwrap();
    assert_eq!(saved.profiles, newer.profiles);
    assert_eq!(saved.global.window_width, width + 50);

    // A file that can no longer be read is never replaced from memory.
    for bytes in [None, Some(b"{broken".as_slice())] {
        assert_eq!(exit_after(width + 50, bytes).as_deref(), bytes);
    }
}

fn test_app(config: Config) -> ManagerApp {
    let startup_mode = window_startup_mode(&config);

    ManagerApp {
        state: Arc::new(Mutex::new(SharedState::new(config, false))),
        profile_selector: ProfileSelector::default(),
        behavior_settings_state: components::behavior_settings::BehaviorSettingsState::default(),
        hotkey_settings_state: components::hotkey_settings::HotkeySettingsState::default(),
        visual_settings_state: components::visual_settings::VisualSettingsState::default(),
        characters_state: components::characters::CharactersState::default(),
        sources_state: components::sources::SourcesTab::default(),
        shutdown_signal: Arc::new(tokio::sync::Notify::new()),
        update_signal: Arc::new(tokio::sync::Notify::new()),
        tray_ready: Arc::new(AtomicBool::new(false)),
        active_tab: ManagerTab::Behavior,
        window_lifecycle: WindowLifecycle::new(startup_mode),
        native_window: OnceCell::new(),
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
    config.global.hide_in_tray = HideInTray::WhenMinimized;
    config.global.start_minimized_to_tray = startup_mode == StartupMode::HideWhenTrayReady;
    config
}

fn mark_tray_ready(app: &ManagerApp) {
    app.tray_ready.store(true, Ordering::Release);
}

#[test]
fn minimized_window_hides_when_tray_is_ready() {
    let mut app = test_app(tray_config(StartupMode::Show));
    mark_tray_ready(&app);

    let output = run_logic(&mut app, true);

    assert_eq!(
        root_commands(&output),
        &[egui::ViewportCommand::Visible(false),]
    );
}

#[test]
fn minimized_window_stays_minimized_when_tray_is_unavailable() {
    let mut app = test_app(tray_config(StartupMode::Show));

    let output = run_logic(&mut app, true);

    assert!(root_commands(&output).is_empty());
}

#[test]
fn startup_hide_waits_until_tray_is_ready() {
    let mut app = test_app(tray_config(StartupMode::HideWhenTrayReady));

    let waiting_output = run_logic(&mut app, false);
    assert!(root_commands(&waiting_output).is_empty());

    mark_tray_ready(&app);
    let ready_output = run_logic(&mut app, false);
    assert_eq!(
        root_commands(&ready_output),
        &[egui::ViewportCommand::Visible(false),]
    );
}

#[test]
fn disabling_either_setting_cancels_pending_startup_hide() {
    for disable_tray in [false, true] {
        let mut app = test_app(tray_config(StartupMode::HideWhenTrayReady));
        {
            let mut state = app
                .state
                .lock()
                .expect("test shared state lock should not be poisoned");
            if disable_tray {
                state.config.global.hide_in_tray = HideInTray::Never;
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
            state.config.global.hide_in_tray = HideInTray::WhenMinimized;
            state.config.global.start_minimized_to_tray = true;
        }
        mark_tray_ready(&app);

        let output = run_logic(&mut app, false);
        assert!(root_commands(&output).is_empty());
    }
}

#[test]
fn tray_show_request_overrides_pending_startup_hide() {
    let mut app = test_app(tray_config(StartupMode::HideWhenTrayReady));
    app.window_lifecycle.show_signal().request();

    let output = run_logic(&mut app, true);

    assert_eq!(
        root_commands(&output),
        &[
            egui::ViewportCommand::Minimized(false),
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
fn closing_to_the_tray_keeps_running_until_the_tray_quits() {
    let mut app = test_app(tray_config(StartupMode::Show));
    app.state.lock().unwrap().config.global.hide_in_tray = HideInTray::WhenClosed;
    let close = |app: &mut ManagerApp| {
        let mut raw_input = egui::RawInput::default();
        let viewport = raw_input.viewports.entry(egui::ViewportId::ROOT);
        let close = egui::ViewportEvent::Close;
        viewport.or_default().events.push(close);
        let mut output = egui::Context::default().run_ui(raw_input, |ui| {
            app.update_logic(ui.ctx());
        });
        output.textures_delta.clear();
        root_commands(&output).contains(&egui::ViewportCommand::CancelClose)
    };

    // Without a tray there would be no way back.
    assert!(!close(&mut app));
    mark_tray_ready(&app);
    assert!(close(&mut app));
    assert!(close(&mut app), "a second click must not end EPM");
    app.state.lock().unwrap().should_quit = true;
    assert!(!close(&mut app));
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
            components::hotkey_settings::HotkeySettingsState::pending_capture_for_test(custom_rule);
        let mut visuals = components::visual_settings::VisualSettingsState::default();
        assert!(hotkeys.is_dialog_open());
        std::fs::write(&path, b"{broken").unwrap();
        assert!(
            ProfileSelector::default()
                .reload_config(&mut state)
                .is_err()
        );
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
        ProfileSelector::default()
            .reload_config(&mut state)
            .unwrap();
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
        let result = crate::manager::key_capture::PositionPickResult::Picked(Position::new(7, 8));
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
            ProfileSelector::default()
                .reload_config(&mut shared)
                .is_ok(),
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
