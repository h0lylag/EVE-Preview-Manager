use super::{ProfileChange, ProfileDetails, SaveMode, SharedState, change_profile_list};
use crate::common::ipc::ConfigMessage;
use crate::common::types::CharacterSettings;
use crate::config::profile::{Config, Profile};

/// As after the daemon first reported this pilot's preview.
fn report_move(state: &mut SharedState, profile: usize) {
    for profile in [
        &mut state.config.profiles[profile],
        &mut state.layouts[profile].reported,
    ] {
        let settings = CharacterSettings::new(10, 20, 30, 40);
        profile
            .character_thumbnails
            .insert("Character".into(), settings);
    }
}

/// The profiles with moves that no save has stored.
fn moved(state: &SharedState) -> Vec<&str> {
    let layouts = state.layouts.iter().filter(|layout| layout.has_moves());
    layouts.map(|layout| layout.profile_name()).collect()
}

#[test]
fn invalid_cycle_group_names_block_saves_and_startup_without_losing_edits() {
    use crate::config::profile::CycleGroup;
    use crate::manager::state::DaemonStatus;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let mut config = Config::default();
    config
        .profiles
        .push(Profile::default_with_name("Other".into(), String::new()));
    config.save_to(&path).unwrap();
    let bytes = std::fs::read(&path).unwrap();
    let mut state = SharedState::at_path(config, &path);
    state.config.profiles[1]
        .cycle_groups
        .push(CycleGroup::default_group());
    state.settings_changed = true;
    report_move(&mut state, 0);
    let snapshot = serde_json::to_value(&state.config).unwrap();
    let error = state.validate_config().unwrap_err().to_string();
    assert!(error.contains("Other") && error.contains("Default"));
    for mode in [
        SaveMode::Explicit,
        SaveMode::Implicit,
        SaveMode::AutoPositions,
        SaveMode::Positions,
    ] {
        assert!(state.persist_config(mode).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(serde_json::to_value(&state.config).unwrap(), snapshot);
        assert!(state.settings_changed);
        assert_eq!(moved(&state).len(), 1);
        assert!(state.config_load_error.is_none());
    }
    assert!(!state.switch_profile(1));
    assert_eq!(state.config.active_profile_idx(), 0);
    state.start_daemon().unwrap();
    assert!(state.daemon.is_none());
    assert_eq!(state.daemon_status, DaemonStatus::Stopped);
    assert!(
        state
            .status_message
            .as_ref()
            .unwrap()
            .text
            .contains("Default")
    );
    let (tx, rx) = ipc_channel::ipc::channel().unwrap();
    state.ipc_config_tx = Some(tx);
    assert!(state.send_initial_config_to_daemon().is_err());
    assert!(rx.try_recv().is_err());
    state.config.profiles[1]
        .rename_cycle_group(1, "Repaired")
        .unwrap();
    state.save_config(SaveMode::Explicit).unwrap();
    assert!(!state.has_unsaved_changes());
    assert!(
        Config::read_from(&path)
            .unwrap()
            .validate_cycle_group_names()
            .is_ok()
    );
}

#[test]
fn test_shared_state_profile_selection() {
    let mut config = Config::default();
    // Add a second profile
    config.profiles.push(Profile::default_with_name(
        "Second".to_string(),
        "Desc".to_string(),
    ));

    // Select the second profile
    config.global.selected_profile = "Second".to_string();

    let state = SharedState::new(config, false);

    // Should find index 1
    assert_eq!(state.config.active_profile_idx(), 1);
}

fn config_with_profiles(names: &[&str], active: &str) -> Config {
    let new = |name: &&str| Profile::default_with_name((*name).into(), String::new());
    let mut config = Config {
        profiles: names.iter().map(new).collect(),
        ..Config::default()
    };
    config.global.selected_profile = active.into();
    config
}

fn details(name: &str) -> ProfileDetails {
    ProfileDetails {
        name: name.into(),
        description: "New description".into(),
    }
}

#[test]
fn profile_changes_keep_the_active_profile_unless_it_is_deleted() {
    use ProfileChange::{Create, Delete, Edit};
    let names = ["A", "B", "C"];
    for (active, change, expected, expected_active) in [
        ("B", Create(details("D")), &["A", "B", "C", "D"][..], "B"),
        ("B", Edit(0, details("D")), &["D", "B", "C"], "B"),
        ("B", Edit(1, details("D")), &["A", "D", "C"], "D"),
        ("B", Delete(0), &["B", "C"], "B"),
        ("B", Delete(1), &["A", "C"], "C"),
        ("B", Delete(2), &["A", "B"], "B"),
        ("C", Delete(2), &["A", "B"], "B"),
    ] {
        let mut config = config_with_profiles(&names, active);
        change_profile_list(&mut config, change.clone());
        let result: Vec<_> = config.profiles.iter().map(|p| &p.profile_name).collect();
        assert_eq!(result, expected, "{change:?}");
        assert_eq!(
            config.global.selected_profile, expected_active,
            "{change:?}"
        );
        let described = |p: &Profile| p.profile_description == "New description";
        assert_eq!(
            config.profiles.iter().any(described),
            !matches!(change, Delete(_)),
        );
    }
}

#[test]
fn duplicated_profile_leaves_only_the_switch_key_behind() {
    let key = |code| {
        Some(crate::config::HotkeyBinding::new(
            code, true, false, false, false,
        ))
    };
    let mut config = config_with_profiles(&["First"], "First");
    let source = &mut config.profiles[0];
    source.hotkey_profile_switch = key(59);
    source.cycle_groups[0].hotkey_forward = key(60);
    source.cycle_groups[0].hotkey_backward = key(61);
    for pilot in ["Alice", "Bob"] {
        source
            .character_hotkeys
            .insert(pilot.into(), key(62).unwrap());
    }
    let original = source.clone();

    change_profile_list(&mut config, ProfileChange::Duplicate(0, details("Copy")));

    // Every profile's switch key is live, but only the loaded profile's other keys are.
    let expected = Profile {
        profile_name: "Copy".into(),
        profile_description: "New description".into(),
        hotkey_profile_switch: None,
        ..original.clone()
    };
    assert_eq!(config.profiles, [original, expected]);
}

#[test]
fn invalid_profile_names_block_profile_switch() {
    let mut config = Config::default();
    config.profiles[0].profile_name = "Mining".to_string();
    config.profiles.push(Profile::default_with_name(
        "MINING".to_string(),
        String::new(),
    ));
    config.global.selected_profile = "Mining".to_string();
    let mut state = SharedState::new(config, false);

    assert!(!state.switch_profile(1));

    assert_eq!(state.config.active_profile_idx(), 0);
    assert_eq!(state.config.global.selected_profile, "Mining");
    assert!(
        state
            .status_message
            .as_ref()
            .is_some_and(|message| message.text.starts_with("Profile switch blocked:"))
    );
}

#[test]
fn profile_name_switch_rejects_invalid_target_profile() {
    let mut config = Config::default();
    let mut target = Profile::default_with_name("Target".to_string(), String::new());
    for alias in ["Browser", " browser "] {
        target.custom_windows.push(
            serde_json::from_value(serde_json::json!({ "alias": alias }))
                .expect("test custom source rule should deserialize"),
        );
    }
    config.profiles.push(target);
    let mut state = SharedState::new(config, false);

    assert!(!state.switch_profile(1));

    assert_eq!(state.config.active_profile_idx(), 0);
    assert_eq!(state.config.global.selected_profile, "default");
    assert!(
        state
            .status_message
            .as_ref()
            .is_some_and(|message| message.text.starts_with("Profile switch blocked:"))
    );
}

#[test]
fn send_initial_config_to_daemon_emits_initial_config() {
    let config = Config::default();
    let mut state = SharedState::new(config, false);
    let (sender, receiver) = ipc_channel::ipc::channel().unwrap();
    state.ipc_config_tx = Some(sender);

    state.send_initial_config_to_daemon().unwrap();

    let ConfigMessage::InitialConfig(config, _) = receiver.recv().unwrap() else {
        panic!("expected startup path to send InitialConfig");
    };
    assert_eq!(config.profile.profile_name, "default");
}

#[test]
fn save_config_is_disk_only_even_with_a_disconnected_daemon_channel() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let config = Config::default();
    config.save_to(&path).unwrap();
    let mut state = SharedState::at_path(config, &path);
    let (sender, receiver) = ipc_channel::ipc::channel().unwrap();
    state.ipc_config_tx = Some(sender);

    state.save_config(SaveMode::Explicit).unwrap();
    assert!(receiver.try_recv().is_err());

    drop(receiver);
    state.save_config(SaveMode::Explicit).unwrap();
}

#[test]
fn failed_discard_preserves_edits_and_blocks_saves_until_reload() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let mut config = Config::default();
    config
        .profiles
        .push(Profile::default_with_name("Second".into(), String::new()));
    config.global.selected_profile = "Second".into();
    config.save_to(&path).unwrap();
    let mut state = SharedState::at_path(config.clone(), &path);
    state.config.global.window_width = 999;
    state.settings_changed = true;
    report_move(&mut state, 1);
    let edited = serde_json::to_value(&state.config).unwrap();
    std::fs::write(&path, b"{broken").unwrap();

    assert!(state.discard_changes().is_err());
    assert_eq!(serde_json::to_value(&state.config).unwrap(), edited);
    assert_eq!(state.config.active_profile_idx(), 1);
    assert_eq!(moved(&state), ["Second"]);
    assert!(state.settings_changed);
    assert!(
        state
            .config_load_error
            .as_ref()
            .unwrap()
            .contains("Saving is blocked")
    );
    for mode in [
        SaveMode::Explicit,
        SaveMode::Implicit,
        SaveMode::AutoPositions,
        SaveMode::Positions,
    ] {
        assert!(state.save_config(mode).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"{broken");
    }

    config.save_to(&path).unwrap();
    let repaired = std::fs::read(&path).unwrap();
    for mode in [
        SaveMode::Explicit,
        SaveMode::Implicit,
        SaveMode::AutoPositions,
        SaveMode::Positions,
    ] {
        assert!(state.save_config(mode).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), repaired);
    }
    state.discard_changes().unwrap();
    assert!(state.config_load_error.is_none());
    assert!(!state.has_unsaved_changes());
    assert_eq!(
        serde_json::to_value(&state.config).unwrap(),
        serde_json::to_value(config).unwrap()
    );
    state.config.global.window_width = 777;
    state.save_config(SaveMode::Explicit).unwrap();
    assert_eq!(Config::read_from(&path).unwrap().global.window_width, 777);
}

#[test]
fn saves_detect_unreadable_or_missing_config_before_writing() {
    for mode in [
        SaveMode::Explicit,
        SaveMode::Implicit,
        SaveMode::AutoPositions,
        SaveMode::Positions,
    ] {
        for missing in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.json");
            if !missing {
                std::fs::write(&path, b"{broken").unwrap();
            }
            let mut state = SharedState::at_path(Config::default(), &path);
            state.settings_changed = true;
            report_move(&mut state, 0);
            assert!(state.save_config(mode).is_err());
            assert!(state.config_load_error.is_some());
            assert!(state.settings_changed);
            assert_eq!(moved(&state).len(), 1);
            if missing {
                assert!(!path.exists());
            } else {
                assert_eq!(std::fs::read(&path).unwrap(), b"{broken");
            }
        }
    }
}

#[test]
fn position_merge_preserves_saved_settings_and_source_identities() {
    use crate::common::types::Dimensions;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let mut config = Config::default();
    let profile = &mut config.profiles[0];
    profile.thumbnail_auto_save_position = true;
    profile
        .custom_windows
        .push(serde_json::from_value(serde_json::json!({"alias": "New Custom"})).unwrap());
    let saved = CharacterSettings {
        alias: Some("Saved alias".into()),
        notes: Some("Saved notes".into()),
        exempt_from_minimize: true,
        ..CharacterSettings::new(1, 2, 30, 40)
    };
    profile
        .character_thumbnails
        .insert("Shared".into(), saved.clone());
    profile
        .custom_source_thumbnails
        .insert("Shared".into(), saved.clone());
    config.save_to(&path).unwrap();
    let mut state = SharedState::at_path(config.clone(), &path);
    state.config.global.window_width += 100;
    let profile = &mut state.config.profiles[0];
    profile.thumbnail_opacity = 42;
    let draft = CharacterSettings {
        alias: Some("Draft alias".into()),
        notes: Some("Draft notes".into()),
        exempt_from_minimize: false,
        ..CharacterSettings::new(10, 20, 300, 400)
    };
    profile
        .character_thumbnails
        .insert("Shared".into(), draft.clone());
    profile.custom_source_thumbnails.insert(
        "Shared".into(),
        CharacterSettings {
            x: 50,
            ..draft.clone()
        },
    );
    profile
        .character_thumbnails
        .insert("New EVE".into(), draft.clone());
    profile
        .custom_source_thumbnails
        .insert("New Custom".into(), draft);
    state.settings_changed = true;
    let memory = serde_json::to_value(&state.config).unwrap();
    state.save_thumbnail_positions().unwrap();

    let expected_profile = &mut config.profiles[0];
    let existing = expected_profile
        .character_thumbnails
        .get_mut("Shared")
        .unwrap();
    existing.x = 10;
    existing.y = 20;
    existing.dimensions = Dimensions::new(300, 400);
    let existing = expected_profile
        .custom_source_thumbnails
        .get_mut("Shared")
        .unwrap();
    existing.x = 50;
    existing.y = 20;
    existing.dimensions = Dimensions::new(300, 400);
    expected_profile
        .character_thumbnails
        .insert("New EVE".into(), CharacterSettings::new(10, 20, 300, 400));
    expected_profile.custom_source_thumbnails.insert(
        "New Custom".into(),
        CharacterSettings::new(10, 20, 300, 400),
    );
    assert_eq!(
        serde_json::to_value(Config::read_from(&path).unwrap()).unwrap(),
        serde_json::to_value(config).unwrap()
    );
    assert_eq!(serde_json::to_value(&state.config).unwrap(), memory);
    assert!(state.settings_changed);
}

#[test]
fn automatic_position_saves_only_clear_eligible_profiles() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let mut config = Config {
        profiles: ["First", "Second", "Third"]
            .into_iter()
            .map(|name| {
                let mut profile = Profile::default_with_name(name.into(), String::new());
                profile.thumbnail_auto_save_position = name != "Second";
                profile
            })
            .collect(),
        ..Config::default()
    };
    config.global.selected_profile = "First".into();
    config.save_to(&path).unwrap();
    let mut state = SharedState::at_path(config, &path);
    state.config.global.selected_profile = "Second".into();
    report_move(&mut state, 0);
    report_move(&mut state, 1);
    // Not a move, so only the action that saves every position stores it.
    state.config.profiles[2]
        .character_thumbnails
        .insert("Character".into(), CharacterSettings::new(10, 20, 30, 40));
    state.persist_config(SaveMode::AutoPositions).unwrap();
    let disk = Config::read_from(&path).unwrap();
    assert_eq!(disk.global.selected_profile, "First");
    assert_eq!(state.config.active_profile_idx(), 1);
    assert_eq!(disk.profiles[0].character_thumbnails["Character"].x, 10);
    assert!(disk.profiles[1].character_thumbnails.is_empty());
    assert!(disk.profiles[2].character_thumbnails.is_empty());
    assert_eq!(moved(&state), ["Second"]);
    assert!(!state.has_automatic_position_changes());
    assert!(state.has_unsaved_changes());
    state.save_thumbnail_positions().unwrap();
    let disk = Config::read_from(&path).unwrap();
    assert!(
        disk.profiles
            .iter()
            .all(|p| p.character_thumbnails["Character"].x == 10)
    );
    assert_eq!(disk.global.selected_profile, "First");
    assert!(!state.has_unsaved_changes());
}

#[test]
fn missing_position_targets_abort_the_entire_save() {
    // Automatic saves skip an unsaved custom source instead; see
    // `unsaved_custom_source_does_not_block_automatic_position_saves`.
    for (mode, missing_profile) in [
        (SaveMode::AutoPositions, true),
        (SaveMode::Positions, true),
        (SaveMode::Positions, false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut config = Config::default();
        config.profiles[0].thumbnail_auto_save_position = true;
        config.save_to(&path).unwrap();
        let original = std::fs::read(&path).unwrap();
        let mut state = SharedState::at_path(config, &path);
        if missing_profile {
            let mut profile = Profile::default_with_name("Unsaved".into(), String::new());
            profile.thumbnail_auto_save_position = true;
            state
                .layouts
                .push(super::ProfileLayout::new(profile.clone(), profile.clone()));
            state.config.profiles.push(profile);
        } else {
            state.config.profiles[0]
                .custom_windows
                .push(serde_json::from_value(serde_json::json!({"alias": "Unsaved"})).unwrap());
            state.config.profiles[0]
                .custom_source_thumbnails
                .insert("Unsaved".into(), CharacterSettings::new(1, 2, 3, 4));
        }
        for profile in 0..state.config.profiles.len() {
            report_move(&mut state, profile);
        }
        state.settings_changed = true;
        assert!(state.persist_config(mode).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert_eq!(moved(&state).len(), state.config.profiles.len());
        assert!(state.settings_changed);
    }
}

#[test]
fn write_failure_retains_work_for_retry() {
    use std::os::fd::AsRawFd;
    for mode in [
        SaveMode::AutoPositions,
        SaveMode::Positions,
        SaveMode::Implicit,
        SaveMode::Explicit,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut config = Config::default();
        config.profiles[0].thumbnail_auto_save_position = true;
        config.save_to(&path).unwrap();
        let original = std::fs::read(&path).unwrap();
        let file = std::fs::File::open(&path).unwrap();
        // procfs permits reading this descriptor but cannot host an atomic-write tempfile.
        let readonly_path = std::path::PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()));
        let mut state = SharedState::at_path(config, &readonly_path);
        report_move(&mut state, 0);
        state.settings_changed = true;
        state.config.profiles[0]
            .character_thumbnails
            .get_mut("Character")
            .unwrap()
            .alias = Some("Main".into());
        let memory = serde_json::to_value(&state.config).unwrap();
        assert!(state.persist_config(mode).is_err());
        assert!(state.config_load_error.is_none());
        assert_eq!(serde_json::to_value(&state.config).unwrap(), memory);
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert!(state.settings_changed);
        assert_eq!(moved(&state).len(), 1);
        state.config_path = path.clone();
        state.persist_config(mode).unwrap();
        assert_eq!(
            Config::read_from(&path).unwrap().profiles[0].character_thumbnails["Character"].x,
            10
        );
        assert_eq!(
            state.settings_changed,
            matches!(mode, SaveMode::AutoPositions | SaveMode::Positions)
        );
        assert!(moved(&state).is_empty());
    }
}

// Return disk, edited, and expected implicit-save configurations. The expected value
// is built directly so the regression does not share the production merge helper.
fn customization_configs() -> (Config, Config, Config) {
    use crate::common::types::{Dimensions, PreviewMode};
    use crate::config::profile::{CycleGroup, CycleSlot};
    let mut saved = Config::default();
    let profile = &mut saved.profiles[0];
    profile.thumbnail_auto_save_position = false;
    profile
        .character_thumbnails
        .insert("Alice".into(), CharacterSettings::new(10, 20, 300, 200));
    profile
        .custom_source_thumbnails
        .insert("Alice".into(), CharacterSettings::new(30, 40, 500, 400));
    profile
        .character_thumbnails
        .insert("Deleted".into(), CharacterSettings::new(1, 2, 3, 4));
    profile
        .custom_source_thumbnails
        .insert("Deleted".into(), CharacterSettings::new(1, 2, 3, 4));
    profile
        .custom_source_thumbnails
        .insert("Old".into(), CharacterSettings::new(5, 6, 7, 8));
    profile.custom_windows = ["Alice", "Old"]
        .into_iter()
        .map(|alias| serde_json::from_value(serde_json::json!({"alias": alias})).unwrap())
        .collect();
    profile.cycle_groups = vec![CycleGroup {
        cycle_list: vec![
            CycleSlot::Source("Old".into()),
            CycleSlot::Eve("Alice".into()),
        ],
        ..CycleGroup::default_group()
    }];
    let mut enabled = profile.clone();
    enabled.profile_name = "Enabled".into();
    enabled.thumbnail_auto_save_position = true;
    saved.profiles.push(enabled);

    let draft_settings = CharacterSettings {
        x: 101,
        y: 202,
        dimensions: Dimensions::new(600, 450),
        alias: Some("Main".into()),
        notes: Some("Keep these notes".into()),
        override_active_border_color: Some("#112233".into()),
        override_inactive_border_color: Some("#445566".into()),
        override_active_border_size: Some(7),
        override_inactive_border_size: Some(3),
        override_text_color: Some("#778899".into()),
        preview_mode: PreviewMode::Static {
            color: "#ABCDEF".into(),
        },
        exempt_from_minimize: true,
        override_render_preview: Some(false),
    };
    let mut edited = saved.clone();
    for profile in &mut edited.profiles {
        profile
            .character_thumbnails
            .insert("Alice".into(), draft_settings.clone());
        profile
            .custom_source_thumbnails
            .insert("Alice".into(), draft_settings.clone());
        profile.character_thumbnails.remove("Deleted");
        profile.custom_source_thumbnails.remove("Deleted");
        // Exact keys: this new identity must not match the saved "Alice".
        profile
            .character_thumbnails
            .insert("alice".into(), draft_settings.clone());
        profile
            .custom_source_thumbnails
            .insert("Old".into(), draft_settings.clone());
        profile.rename_custom_source_alias(1, "Renamed").unwrap();
    }
    let mut new_profile = edited.profiles[0].clone();
    new_profile.profile_name = "New Profile".into();
    edited.profiles.push(new_profile);
    edited.profiles.swap(0, 1);
    let mut expected = edited.clone();
    let profile = &mut expected.profiles[1];
    let character = profile.character_thumbnails.get_mut("Alice").unwrap();
    character.x = 10;
    character.y = 20;
    character.dimensions = Dimensions::new(300, 200);
    let custom = profile.custom_source_thumbnails.get_mut("Alice").unwrap();
    custom.x = 30;
    custom.y = 40;
    custom.dimensions = Dimensions::new(500, 400);
    (saved, edited, expected)
}

#[test]
fn implicit_save_preserves_customizations_and_current_identities() {
    for mode in [SaveMode::Implicit, SaveMode::Explicit] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let (saved, edited, expected) = customization_configs();
        saved.save_to(&path).unwrap();
        // Everything that differs from the file was moved on the screen.
        let mut state = SharedState::at_path(edited.clone(), &path);
        state.settings_changed = true;
        state.save_config(mode).unwrap();
        let disk = Config::read_from(&path).unwrap();
        assert_eq!(
            disk.get_active_profile().unwrap().character_thumbnails["Alice"]
                .alias
                .as_deref(),
            Some("Main")
        );
        let expected = if mode == SaveMode::Implicit {
            expected
        } else {
            edited.clone()
        };
        assert_eq!(
            serde_json::to_value(&disk).unwrap(),
            serde_json::to_value(&expected).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&state.config).unwrap(),
            serde_json::to_value(&edited).unwrap()
        );
        // Moves that automatic saving is off for stay unsaved.
        assert_eq!(state.has_unsaved_changes(), mode == SaveMode::Implicit);
        assert!(!state.has_automatic_position_changes());
        state.discard_changes().unwrap();
        assert_eq!(
            serde_json::to_value(&state.config).unwrap(),
            serde_json::to_value(&expected).unwrap()
        );
    }
}

#[test]
fn startup_snapshot_preserves_customizations_with_consistent_saved_geometry() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let (saved, edited, expected) = customization_configs();
    saved.save_to(&path).unwrap();
    let disk_bytes = std::fs::read(&path).unwrap();
    let mut state = SharedState::at_path(saved, &path);
    state.config = edited;
    let (tx, rx) = ipc_channel::ipc::channel().unwrap();
    state.ipc_config_tx = Some(tx);
    for profile in &expected.profiles {
        state.config.global.selected_profile = profile.profile_name.clone();
        let memory = serde_json::to_value(&state.config).unwrap();
        state.send_initial_config_to_daemon().unwrap();
        let ConfigMessage::InitialConfig(snapshot, _) = rx.recv().unwrap() else {
            panic!("expected initial configuration");
        };
        assert_eq!(
            serde_json::to_value(&snapshot.profile).unwrap(),
            serde_json::to_value(profile).unwrap()
        );
        assert_eq!(serde_json::to_value(&state.config).unwrap(), memory);
    }
    assert_eq!(std::fs::read(&path).unwrap(), disk_bytes);
}

#[test]
fn startup_snapshot_keeps_current_settings_when_disk_is_unreadable() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let (_, edited, _) = customization_configs();
    std::fs::write(&path, b"{broken").unwrap();
    let mut state = SharedState::at_path(edited.clone(), &path);
    let (tx, rx) = ipc_channel::ipc::channel().unwrap();
    state.ipc_config_tx = Some(tx);
    state.send_initial_config_to_daemon().unwrap();
    let ConfigMessage::InitialConfig(snapshot, _) = rx.recv().unwrap() else {
        panic!("expected initial configuration");
    };
    let profile = edited.get_active_profile().unwrap();
    assert_eq!(
        serde_json::to_value(&snapshot.profile).unwrap(),
        serde_json::to_value(profile).unwrap()
    );
    assert_eq!(std::fs::read(&path).unwrap(), b"{broken");
}
