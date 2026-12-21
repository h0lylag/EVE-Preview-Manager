#[test]
fn custom_rules_require_every_defined_pattern() {
    use super::CustomWindowRule;
    let rule = |title: Option<&str>, class: Option<&str>| CustomWindowRule {
        title_pattern: title.map(str::to_string),
        class_pattern: class.map(str::to_string),
        ..serde_json::from_str(r#"{"title_pattern":null,"class_pattern":null,"alias":"a"}"#)
            .unwrap()
    };

    let title_only = rule(Some("discord"), None);
    assert!(title_only.matches("#fleet - Discord", "anything"));
    assert!(!title_only.matches("Firefox", "discord"));

    let class_only = rule(None, Some("FIREFOX"));
    assert!(class_only.matches("any title", "firefox"));
    assert!(!class_only.matches("firefox", "chromium"));

    let both = rule(Some("map"), Some("firefox"));
    assert!(both.matches("Dotlan Map", "firefox"));
    assert!(!both.matches("Dotlan Map", "chromium"));
    assert!(!both.matches("Inbox", "firefox"));

    assert!(!rule(None, None).matches("anything", "anything"));
}

#[test]
fn cycle_group_names_validate_and_rename_without_losing_contents() {
    use super::{CycleGroup, CycleSlot, Profile};
    let mut profile = Profile::default_with_name("Mining".into(), String::new());
    profile.cycle_groups[0].name = "Fleet".into();
    profile.cycle_groups[0].cycle_list = vec![CycleSlot::Eve("Alice".into())];
    profile.cycle_groups.push(CycleGroup {
        name: "Other".into(),
        ..CycleGroup::default_group()
    });
    for bad in ["", "  ", "Other", " other ", "OTHER"] {
        assert!(profile.rename_cycle_group(0, bad).is_err());
        assert_eq!(profile.cycle_groups[0].name, "Fleet");
    }
    assert!(!profile.rename_cycle_group(0, " Fleet ").unwrap());
    assert!(profile.rename_cycle_group(0, "  Main  Fleet  ").unwrap());
    assert_eq!(profile.cycle_groups[0].name, "Main  Fleet");
    assert_eq!(
        profile.cycle_groups[0].cycle_list,
        vec![CycleSlot::Eve("Alice".into())]
    );
    assert!(profile.rename_cycle_group(99, "Lost").is_err());
    for bad in ["Main  Fleet", "MAIN  FLEET", "", " ", " Padded", "Padded "] {
        profile.cycle_groups[1].name = bad.into();
        let error = profile.validate_cycle_group_names().unwrap_err();
        assert!(error.contains("Mining"));
        assert!(error.contains(bad));
    }
}

#[test]
fn cycle_group_names_protect_existing_files_and_allow_reuse_across_profiles() {
    use super::{Config, CycleGroup, Profile};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let mut config = Config::default();
    config
        .profiles
        .push(Profile::default_with_name("Other".into(), String::new()));
    config.save_to(&path).unwrap(); // Both profiles may contain Default.
    config.profiles[1]
        .cycle_groups
        .push(CycleGroup::default_group());
    let bytes = serde_json::to_vec_pretty(&config).unwrap();
    std::fs::write(&path, &bytes).unwrap();
    let loaded = Config::load_from(&path).unwrap();
    assert!(loaded.validate_cycle_group_names().is_err());
    assert!(loaded.save_to(&path).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    assert!(Config::read_from(&path).is_ok());
}

#[test]
fn cycle_group_unused_names_respect_normalized_collisions() {
    use super::{CycleGroup, Profile};
    let profile = Profile {
        cycle_groups: [
            "new group",
            " New Group 2 ",
            "Fleet (Copy)",
            "FLEET (COPY) 2",
            "Fleet (Copy) 4",
        ]
        .into_iter()
        .map(|name| CycleGroup {
            name: name.into(),
            ..CycleGroup::default_group()
        })
        .collect(),
        ..Profile::default()
    };
    assert_eq!(
        profile.unused_cycle_group_name(" New Group "),
        "New Group 3"
    );
    assert_eq!(
        profile.unused_cycle_group_name("Fleet (Copy)"),
        "Fleet (Copy) 3"
    );
    assert_eq!(profile.unused_cycle_group_name("Other"), "Other");
}

#[test]
fn load_errors_preserve_existing_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    for bytes in [b"{broken".as_slice(), &[0xff, 0xfe]] {
        std::fs::write(&path, bytes).unwrap();
        assert!(super::Config::load_from(&path).is_err());
        assert!(super::Config::read_from(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    let marker = path.join("marker");
    std::fs::write(&marker, b"keep").unwrap();
    assert!(super::Config::load_from(&path).is_err());
    assert_eq!(std::fs::read(marker).unwrap(), b"keep");
    // A non-directory parent is an inspection error, not first-run absence.
    let parent = dir.path().join("file");
    std::fs::write(&parent, b"keep").unwrap();
    assert!(super::Config::load_from(&parent.join("config.json")).is_err());
    assert_eq!(std::fs::read(parent).unwrap(), b"keep");
}

#[test]
fn read_missing_config_does_not_initialize_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nested/config.json");
    assert!(super::Config::read_from(&path).is_err());
    assert!(!path.parent().unwrap().exists());
    super::Config::load_from(&path).unwrap();
    assert!(super::Config::read_from(&path).is_ok());
}

#[cfg(unix)]
#[test]
fn load_does_not_replace_a_dangling_symlink() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    std::os::unix::fs::symlink("missing.json", &path).unwrap();
    assert!(super::Config::load_from(&path).is_err());
    assert_eq!(
        std::fs::read_link(&path).unwrap(),
        std::path::Path::new("missing.json")
    );
    assert!(!dir.path().join("missing.json").exists());
}

use super::*;
use crate::common::types::CharacterSettings;

fn test_custom_rule(alias: &str) -> CustomWindowRule {
    CustomWindowRule {
        title_pattern: Some(alias.to_string()),
        class_pattern: None,
        alias: alias.to_string(),
        default_width: default_thumbnail_width(),
        default_height: default_thumbnail_height(),
        limit: false,
        active_border_color: None,
        inactive_border_color: None,
        active_border_size: None,
        inactive_border_size: None,
        text_color: None,
        text_size: None,
        text_x: None,
        text_y: None,
        preview_mode: None,
        exempt_from_minimize: false,
        override_render_preview: None,
        hotkey: None,
    }
}

fn config_with_profile_names(names: &[&str]) -> Config {
    let mut config = Config::default();
    let template = config.profiles[0].clone();
    config.profiles = names
        .iter()
        .map(|name| {
            let mut profile = template.clone();
            profile.profile_name = (*name).to_string();
            profile
        })
        .collect();
    if let Some(name) = names.first() {
        config.global.selected_profile = (*name).to_string();
    }
    config
}

#[test]
fn test_profile_default_with_name() {
    let profile =
        Profile::default_with_name("Test Profile".to_string(), "A test profile".to_string());

    assert_eq!(profile.profile_name, "Test Profile");
    assert_eq!(profile.profile_description, "A test profile");
    assert_eq!(
        profile.thumbnail_opacity,
        crate::common::constants::defaults::thumbnail::OPACITY_PERCENT
    );
    assert_eq!(
        profile.thumbnail_active_border_size,
        crate::common::constants::defaults::border::SIZE
    );
    assert!(profile.character_thumbnails.is_empty());
    assert!(profile.custom_source_thumbnails.is_empty());
}

#[test]
fn profile_name_validation_returns_trimmed_name() {
    let config = config_with_profile_names(&["Mining"]);

    assert_eq!(
        config.validate_profile_name(None, "  PvP  "),
        Ok("PvP".to_string())
    );
}

#[test]
fn profile_name_validation_rejects_empty_names() {
    let config = Config::default();

    for candidate in ["", " \t\n"] {
        assert_eq!(
            config.validate_profile_name(None, candidate),
            Err("Profile name cannot be empty".to_string())
        );
    }
}

#[test]
fn profile_name_validation_rejects_case_insensitive_trimmed_duplicates() {
    let config = config_with_profile_names(&["Mining"]);

    for candidate in [" mining ", "MINING"] {
        assert_eq!(
            config.validate_profile_name(None, candidate),
            Err(format!(
                "Another profile already uses '{}'",
                candidate.trim()
            ))
        );
    }
}

#[test]
fn profile_name_validation_excludes_profile_being_edited() {
    let config = config_with_profile_names(&["Mining", "PvP"]);

    assert_eq!(
        config.validate_profile_name(Some(0), " MINING "),
        Ok("MINING".to_string())
    );
    assert_eq!(
        config.validate_profile_name(Some(0), "pvp"),
        Err("Another profile already uses 'pvp'".to_string())
    );
}

#[test]
fn profile_names_validation_rejects_noncanonical_names() {
    let blank = config_with_profile_names(&[" \t"]);
    assert_eq!(
        blank.validate_profile_names(),
        Err("Profile name cannot be empty".to_string())
    );

    let padded = config_with_profile_names(&[" Mining "]);
    assert_eq!(
        padded.validate_profile_names(),
        Err("Profile name 'Mining' has leading or trailing whitespace".to_string())
    );
}

#[test]
fn profile_names_validation_rejects_case_insensitive_duplicates() {
    let config = config_with_profile_names(&["Mining", "MINING"]);

    assert_eq!(
        config.validate_profile_names(),
        Err("Duplicate profile name 'Mining'".to_string())
    );
}

#[test]
fn invalid_profile_names_do_not_replace_saved_config() {
    let temp_dir = tempfile::tempdir().unwrap();
    let config_path = temp_dir.path().join("config.json");
    let valid = config_with_profile_names(&["Mining"]);
    valid.save_to(&config_path).unwrap();
    let saved = fs::read(&config_path).unwrap();

    let invalid = config_with_profile_names(&["Mining", "MINING"]);
    assert!(invalid.save_to(&config_path).is_err());
    assert_eq!(fs::read(&config_path).unwrap(), saved);
}

#[test]
fn invalid_profile_names_load_for_repair() {
    let temp_dir = tempfile::tempdir().unwrap();
    let config_path = temp_dir.path().join("config.json");
    let invalid = config_with_profile_names(&["Mining", "MINING"]);
    fs::write(&config_path, serde_json::to_vec_pretty(&invalid).unwrap()).unwrap();

    let loaded = Config::load_from(&config_path).unwrap();
    assert_eq!(loaded.profiles.len(), 2);
    assert_eq!(
        loaded.validate_profile_names(),
        Err("Duplicate profile name 'Mining'".to_string())
    );
}

#[test]
fn custom_source_alias_validation_allows_eve_name_collision() {
    let mut profile = Profile::default();
    profile.character_thumbnails.insert(
        "h0ly lag".to_string(),
        CharacterSettings::new(10, 20, 300, 200),
    );
    profile.custom_windows.push(test_custom_rule("h0ly lag"));

    assert!(profile.validate_custom_source_aliases().is_ok());
}

#[test]
fn custom_source_alias_validation_rejects_duplicate_sources_case_insensitively() {
    let mut profile = Profile::default();
    profile.custom_windows.push(test_custom_rule("Browser"));
    profile.custom_windows.push(test_custom_rule(" browser "));

    assert!(profile.validate_custom_source_aliases().is_err());
}

#[test]
fn rename_custom_source_alias_migrates_source_state_only() {
    let mut profile = Profile::default();
    profile.custom_windows.push(test_custom_rule("Old"));
    profile
        .custom_source_thumbnails
        .insert("Old".to_string(), CharacterSettings::new(10, 20, 300, 200));
    profile.cycle_groups[0].cycle_list = vec![
        CycleSlot::Source("Old".to_string()),
        CycleSlot::Eve("Old".to_string()),
    ];

    assert_eq!(profile.rename_custom_source_alias(0, "New"), Ok(true));

    assert!(!profile.custom_source_thumbnails.contains_key("Old"));
    assert!(profile.custom_source_thumbnails.contains_key("New"));
    assert_eq!(
        profile.cycle_groups[0].cycle_list,
        vec![
            CycleSlot::Source("New".to_string()),
            CycleSlot::Eve("Old".to_string())
        ]
    );
}

#[test]
fn rename_custom_source_alias_migrates_normalized_source_slots() {
    let mut profile = Profile::default();
    profile.custom_windows.push(test_custom_rule(" Old "));
    profile.cycle_groups[0].cycle_list = vec![
        CycleSlot::Source("old".to_string()),
        CycleSlot::Eve("old".to_string()),
    ];

    assert_eq!(profile.rename_custom_source_alias(0, "New"), Ok(true));

    assert_eq!(
        profile.cycle_groups[0].cycle_list,
        vec![
            CycleSlot::Source("New".to_string()),
            CycleSlot::Eve("old".to_string())
        ]
    );
}

#[test]
fn rename_legacy_duplicate_custom_source_copies_shared_settings() {
    let mut profile = Profile::default();
    profile.custom_windows.push(test_custom_rule("Old"));
    profile.custom_windows.push(test_custom_rule("Old"));
    profile
        .custom_source_thumbnails
        .insert("Old".to_string(), CharacterSettings::new(10, 20, 300, 200));
    profile.cycle_groups[0]
        .cycle_list
        .push(CycleSlot::Source("Old".to_string()));

    assert_eq!(profile.rename_custom_source_alias(1, "New"), Ok(true));

    assert!(profile.custom_source_thumbnails.contains_key("Old"));
    assert_eq!(
        profile.custom_source_thumbnails.get("New"),
        profile.custom_source_thumbnails.get("Old")
    );
    assert_eq!(
        profile.cycle_groups[0].cycle_list,
        vec![CycleSlot::Source("Old".to_string())]
    );
}

#[test]
fn rename_legacy_duplicate_custom_source_finds_shared_settings_case_insensitively() {
    let mut profile = Profile::default();
    profile.custom_windows.push(test_custom_rule("Old"));
    profile.custom_windows.push(test_custom_rule(" old "));
    profile
        .custom_source_thumbnails
        .insert("Old".to_string(), CharacterSettings::new(10, 20, 300, 200));

    assert_eq!(profile.rename_custom_source_alias(1, "New"), Ok(true));

    assert!(profile.custom_source_thumbnails.contains_key("Old"));
    assert_eq!(
        profile.custom_source_thumbnails.get("New"),
        profile.custom_source_thumbnails.get("Old")
    );
}

#[test]
fn a_pilot_and_a_custom_source_with_one_name_are_deleted_independently() {
    let pilot = CycleSlot::Eve("Shared".into());
    let source = CycleSlot::Source("Shared".into());
    let mut profile = Profile::default_with_name("Test".into(), String::new());
    profile.custom_windows.push(test_custom_rule("Shared"));
    for thumbnails in [
        &mut profile.character_thumbnails,
        &mut profile.custom_source_thumbnails,
    ] {
        thumbnails.insert("Shared".into(), CharacterSettings::new(10, 20, 300, 200));
    }
    let key = crate::config::HotkeyBinding::new(59, true, false, false, false);
    profile.character_hotkeys.insert("Shared".into(), key);
    profile.cycle_groups[0].cycle_list = vec![pilot.clone(), source.clone()];

    let mut without_pilot = profile.clone();
    without_pilot.remove_character("Shared");
    let mut expected = profile.clone();
    expected.character_thumbnails.clear();
    expected.character_hotkeys.clear();
    expected.cycle_groups[0].cycle_list = vec![source];
    assert_eq!(without_pilot, expected);

    let mut without_source = profile.clone();
    assert!(without_source.remove_custom_source_rule(0));
    profile.custom_windows.clear();
    profile.custom_source_thumbnails.clear();
    profile.cycle_groups[0].cycle_list = vec![pilot];
    assert_eq!(without_source, profile);
}

#[test]
fn a_missing_selected_profile_falls_back_to_the_first_one() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let profiles = ["a", "b"].map(|name| Profile::default_with_name(name.into(), String::new()));
    for (selected, loaded) in [("b", "b"), ("gone", "a"), ("B", "a")] {
        let json = serde_json::json!({
            "global": { "selected_profile": selected }, "profiles": profiles
        });
        fs::write(&path, json.to_string()).unwrap();
        let config = Config::load_from(&path).unwrap();
        assert_eq!(config.global.selected_profile, loaded);
    }
}

#[test]
fn remove_custom_source_rule_cleans_source_state_only_when_alias_is_unused() {
    let mut profile = Profile::default();
    profile.custom_windows.push(test_custom_rule("Shared"));
    profile.custom_source_thumbnails.insert(
        "Shared".to_string(),
        CharacterSettings::new(10, 20, 300, 200),
    );
    profile.cycle_groups[0].cycle_list = vec![
        CycleSlot::Source("Shared".to_string()),
        CycleSlot::Eve("Shared".to_string()),
    ];

    assert!(profile.remove_custom_source_rule(0));

    assert!(!profile.custom_source_thumbnails.contains_key("Shared"));
    assert_eq!(
        profile.cycle_groups[0].cycle_list,
        vec![CycleSlot::Eve("Shared".to_string())]
    );
}

#[test]
fn remove_custom_source_rule_preserves_state_for_remaining_normalized_duplicate() {
    let mut profile = Profile::default();
    profile.custom_windows.push(test_custom_rule("Shared"));
    profile.custom_windows.push(test_custom_rule(" shared "));
    profile.custom_source_thumbnails.insert(
        "Shared".to_string(),
        CharacterSettings::new(10, 20, 300, 200),
    );
    profile.cycle_groups[0]
        .cycle_list
        .push(CycleSlot::Source("Shared".to_string()));

    assert!(profile.remove_custom_source_rule(0));

    assert!(profile.custom_source_thumbnails.contains_key("Shared"));
    assert_eq!(
        profile.cycle_groups[0].cycle_list,
        vec![CycleSlot::Source("Shared".to_string())]
    );
}

#[test]
fn remove_custom_source_rule_cleans_normalized_settings_when_alias_is_unused() {
    let mut profile = Profile::default();
    profile.custom_windows.push(test_custom_rule(" Shared "));
    profile.custom_source_thumbnails.insert(
        "shared".to_string(),
        CharacterSettings::new(10, 20, 300, 200),
    );
    profile.cycle_groups[0].cycle_list = vec![
        CycleSlot::Source("shared".to_string()),
        CycleSlot::Eve("shared".to_string()),
    ];

    assert!(profile.remove_custom_source_rule(0));

    assert!(profile.custom_source_thumbnails.is_empty());
    assert_eq!(
        profile.cycle_groups[0].cycle_list,
        vec![CycleSlot::Eve("shared".to_string())]
    );
}

#[test]
fn json_deserialization_preserves_same_name_eve_entries() {
    let mut config = Config::default();
    let profile = &mut config.profiles[0];
    profile.character_thumbnails.insert(
        "h0ly lag".to_string(),
        CharacterSettings::new(10, 20, 300, 200),
    );
    profile.custom_windows.push(test_custom_rule("h0ly lag"));
    profile.cycle_groups[0]
        .cycle_list
        .push(CycleSlot::Eve("h0ly lag".to_string()));

    let json = serde_json::to_string(&config).unwrap();
    let deserialized: Config = serde_json::from_str(&json).unwrap();
    let profile = &deserialized.profiles[0];

    assert!(profile.character_thumbnails.contains_key("h0ly lag"));
    assert!(profile.custom_source_thumbnails.contains_key("h0ly lag"));
    assert_eq!(
        profile.cycle_groups[0].cycle_list,
        vec![CycleSlot::Eve("h0ly lag".to_string())]
    );
}

#[test]
fn test_config_default() {
    let config = Config::default();

    assert_eq!(config.profiles.len(), 1);
    assert_eq!(
        config.global.selected_profile,
        crate::common::constants::defaults::behavior::PROFILE_NAME
    );
    assert_eq!(
        config.global.window_width,
        crate::common::constants::defaults::manager::WINDOW_WIDTH
    );
    assert_eq!(
        config.global.window_height,
        crate::common::constants::defaults::manager::WINDOW_HEIGHT
    );
}

#[test]
fn test_profile_serialization() {
    let mut profile = Profile::default_with_name("Test".to_string(), String::new());
    profile.thumbnail_default_position_enabled = true;
    profile.thumbnail_default_position = Position::new(321, 654);
    profile.character_thumbnails.insert(
        "TestChar".to_string(),
        CharacterSettings::new(100, 200, 480, 270),
    );

    let json = serde_json::to_string(&profile).unwrap();
    let deserialized: Profile = serde_json::from_str(&json).unwrap();

    assert_eq!(deserialized.profile_name, "Test");
    assert!(deserialized.thumbnail_default_position_enabled);
    assert_eq!(
        deserialized.thumbnail_default_position,
        Position::new(321, 654)
    );
    assert_eq!(deserialized.character_thumbnails.len(), 1);
    assert!(deserialized.character_thumbnails.contains_key("TestChar"));
}

#[test]
fn test_disabled_default_position_retains_coordinates() {
    let mut profile = Profile::default_with_name("Test".to_string(), String::new());
    profile.thumbnail_default_position_enabled = false;
    profile.thumbnail_default_position = Position::new(321, 654);

    let json = serde_json::to_string(&profile).unwrap();
    let deserialized: Profile = serde_json::from_str(&json).unwrap();

    assert!(!deserialized.thumbnail_default_position_enabled);
    assert_eq!(
        deserialized.thumbnail_default_position,
        Position::new(321, 654)
    );
}

#[test]
fn test_legacy_default_position_option_enables_setting() {
    let profile = Profile::default_with_name("Legacy Position".to_string(), String::new());
    let mut json_value = serde_json::to_value(&profile).unwrap();

    if let Some(obj) = json_value.as_object_mut() {
        obj.remove("thumbnail_default_position_enabled");
        obj.insert(
            "thumbnail_default_position".to_string(),
            serde_json::json!({ "x": 321, "y": 654 }),
        );
    }

    let deserialized = crate::config::migration::read_profile(json_value).unwrap();
    assert!(deserialized.thumbnail_default_position_enabled);
    assert_eq!(
        deserialized.thumbnail_default_position,
        Position::new(321, 654)
    );
}

#[test]
fn test_config_serialization_roundtrip() {
    let mut config = Config::default();
    config.profiles[0].character_thumbnails.insert(
        "Character1".to_string(),
        CharacterSettings::new(50, 100, 640, 360),
    );

    let json = serde_json::to_string_pretty(&config).unwrap();
    let deserialized: Config = serde_json::from_str(&json).unwrap();

    assert_eq!(deserialized.profiles.len(), config.profiles.len());
    assert_eq!(
        deserialized.profiles[0].character_thumbnails.len(),
        config.profiles[0].character_thumbnails.len()
    );
}

#[test]
fn test_global_settings_defaults() {
    let settings = GlobalSettings::default();

    assert_eq!(settings.selected_profile, "default");
    assert_eq!(
        settings.window_width,
        crate::common::constants::defaults::manager::WINDOW_WIDTH
    );
    assert_eq!(
        settings.window_height,
        crate::common::constants::defaults::manager::WINDOW_HEIGHT
    );
    assert_eq!(
        settings.backup_enabled,
        crate::common::constants::config::backup::ENABLED
    );
    assert_eq!(
        settings.backup_interval_days,
        crate::common::constants::config::backup::INTERVAL_DAYS
    );
    assert_eq!(
        settings.backup_retention_count,
        crate::common::constants::config::backup::RETENTION_COUNT
    );
    assert_eq!(settings.hide_in_tray, HideInTray::Never);
    assert!(!settings.start_minimized_to_tray);
}

#[test]
fn the_tray_setting_of_older_versions_is_carried_over() {
    let read = |json| {
        let settings: GlobalSettings = serde_json::from_value(json).unwrap();
        settings.hide_in_tray
    };
    use serde_json::json;
    assert_eq!(read(json!({})), HideInTray::Never);
    assert_eq!(read(json!({"minimize_to_tray": false})), HideInTray::Never);
    assert_eq!(
        read(json!({"minimize_to_tray": true, "backup_enabled": false})),
        HideInTray::WhenMinimized
    );
    assert_eq!(
        read(json!({"minimize_to_tray": true, "hide_in_tray": "when_closed"})),
        HideInTray::WhenClosed
    );

    for hide_in_tray in [
        HideInTray::Never,
        HideInTray::WhenClosed,
        HideInTray::WhenMinimized,
        HideInTray::WhenMinimizedOrClosed,
    ] {
        let settings = GlobalSettings {
            hide_in_tray,
            ..GlobalSettings::default()
        };
        let json = serde_json::to_value(settings).unwrap();
        assert_eq!(json.get("minimize_to_tray"), None);
        assert_eq!(read(json), hide_in_tray);
    }
}

#[test]
fn test_profile_behavior_defaults() {
    let profile = Profile::default_with_name("Test".to_string(), String::new());

    // Test migrated behavior settings are properly defaulted
    assert_eq!(
        profile.thumbnail_snap_threshold,
        crate::common::constants::defaults::behavior::SNAP_THRESHOLD
    );
    assert_eq!(
        profile.thumbnail_preserve_position_on_swap,
        crate::common::constants::defaults::behavior::PRESERVE_POSITION_ON_SWAP
    );
    assert!(!profile.thumbnail_show_logged_out_character_name);
    assert_eq!(
        profile.hotkey_logged_out_unidentified_cycle_mode,
        LoggedOutUnidentifiedCycleMode::SeparateHotkeys
    );
    assert!(
        profile
            .hotkey_logged_out_unidentified_cycle_forward
            .is_none()
    );
    assert!(
        profile
            .hotkey_logged_out_unidentified_cycle_backward
            .is_none()
    );
    assert_eq!(
        profile.thumbnail_default_width,
        crate::common::constants::defaults::thumbnail::WIDTH
    );
    assert_eq!(
        profile.thumbnail_default_height,
        crate::common::constants::defaults::thumbnail::HEIGHT
    );
    assert!(!profile.thumbnail_default_position_enabled);
    assert_eq!(profile.thumbnail_default_position, Position::default());
    assert_eq!(
        profile.client_minimize_on_switch,
        crate::common::constants::defaults::behavior::MINIMIZE_CLIENTS_ON_SWITCH
    );
    assert_eq!(
        profile.thumbnail_hide_not_focused,
        crate::common::constants::defaults::behavior::HIDE_WHEN_NO_FOCUS
    );
}

#[test]
fn test_profile_with_hotkeys() {
    let mut profile = Profile::default_with_name("Hotkey Test".to_string(), String::new());
    profile.cycle_groups[0].hotkey_forward = Some(crate::config::HotkeyBinding::new(
        15, false, false, false, false,
    ));
    profile.cycle_groups[0].hotkey_backward = Some(crate::config::HotkeyBinding::new(
        15, false, true, false, false,
    ));

    assert!(profile.cycle_groups[0].hotkey_forward.is_some());
    assert!(profile.cycle_groups[0].hotkey_backward.is_some());

    let json = serde_json::to_string(&profile).unwrap();
    let deserialized: Profile = serde_json::from_str(&json).unwrap();

    assert_eq!(
        deserialized.cycle_groups[0].hotkey_forward,
        profile.cycle_groups[0].hotkey_forward
    );
    assert_eq!(
        deserialized.cycle_groups[0].hotkey_backward,
        profile.cycle_groups[0].hotkey_backward
    );
}

#[test]
fn test_logged_out_unidentified_cycle_mode_serialization() {
    let mut profile = Profile::default_with_name("Unidentified Test".to_string(), String::new());
    profile.hotkey_logged_out_unidentified_cycle_mode =
        LoggedOutUnidentifiedCycleMode::AppendToGroups;
    profile.hotkey_logged_out_unidentified_cycle_forward = Some(crate::config::HotkeyBinding::new(
        16, false, false, false, false,
    ));
    profile.hotkey_logged_out_unidentified_cycle_backward = Some(
        crate::config::HotkeyBinding::new(17, false, false, false, false),
    );

    let json = serde_json::to_string(&profile).unwrap();
    assert!(json.contains("append_to_groups"));

    let deserialized: Profile = serde_json::from_str(&json).unwrap();
    assert_eq!(
        deserialized.hotkey_logged_out_unidentified_cycle_mode,
        LoggedOutUnidentifiedCycleMode::AppendToGroups
    );
    assert_eq!(
        deserialized.hotkey_logged_out_unidentified_cycle_forward,
        profile.hotkey_logged_out_unidentified_cycle_forward
    );
    assert_eq!(
        deserialized.hotkey_logged_out_unidentified_cycle_backward,
        profile.hotkey_logged_out_unidentified_cycle_backward
    );
}

#[test]
fn test_logged_out_unidentified_cycle_missing_fields_default() {
    let profile = Profile::default_with_name("Missing Fields".to_string(), String::new());
    let mut json_value = serde_json::to_value(&profile).unwrap();

    if let Some(obj) = json_value.as_object_mut() {
        obj.remove("thumbnail_default_position_enabled");
        obj.remove("thumbnail_default_position");
        obj.remove("hotkey_logged_out_unidentified_cycle");
        obj.remove("hotkey_logged_out_unidentified_cycle_mode");
        obj.remove("hotkey_logged_out_unidentified_cycle_forward");
        obj.remove("hotkey_logged_out_unidentified_cycle_backward");
    }

    let deserialized = crate::config::migration::read_profile(json_value).unwrap();
    assert!(!deserialized.thumbnail_default_position_enabled);
    assert_eq!(deserialized.thumbnail_default_position, Position::default());
    assert_eq!(
        deserialized.hotkey_logged_out_unidentified_cycle_mode,
        LoggedOutUnidentifiedCycleMode::SeparateHotkeys
    );
    assert!(
        deserialized
            .hotkey_logged_out_unidentified_cycle_forward
            .is_none()
    );
    assert!(
        deserialized
            .hotkey_logged_out_unidentified_cycle_backward
            .is_none()
    );
}

#[test]
fn the_skip_click_is_off_in_older_files_and_keeps_an_existing_skip_hotkey() {
    use super::PreviewClick;
    let hotkey = crate::config::HotkeyBinding::new(59, true, false, false, false);
    let mut profile = Profile {
        hotkey_toggle_skip: Some(hotkey.clone()),
        ..Profile::default()
    };
    let mut older = serde_json::to_value(&profile).unwrap();
    older.as_object_mut().unwrap().remove("click_toggle_skip");
    let loaded: Profile = serde_json::from_value(older).unwrap();
    assert_eq!(loaded.click_toggle_skip, None);
    assert_eq!(loaded.hotkey_toggle_skip, Some(hotkey));

    for click in PreviewClick::ALL {
        profile.click_toggle_skip = Some(click);
        let saved = serde_json::to_string(&profile).unwrap();
        let loaded: Profile = serde_json::from_str(&saved).unwrap();
        assert_eq!(loaded.click_toggle_skip, Some(click));
    }
}

#[test]
fn test_profile_cycle_group() {
    let mut profile = Profile::default_with_name("Cycle Test".to_string(), String::new());
    // Populate the default group
    profile.cycle_groups[0].cycle_list = vec![
        CycleSlot::Eve("Character1".to_string()),
        CycleSlot::Eve("Character2".to_string()),
        CycleSlot::Eve("Character3".to_string()),
    ];

    assert_eq!(profile.cycle_groups[0].cycle_list.len(), 3);
    assert_eq!(
        profile.cycle_groups[0].cycle_list[0],
        CycleSlot::Eve("Character1".to_string())
    );
}

#[test]
fn test_migration_legacy_hotkeys() {
    // Start with a valid default profile to ensure all required fields are present
    let default_profile = Profile::default_with_name("Legacy Test".to_string(), String::new());
    let mut json_value = serde_json::to_value(&default_profile).unwrap();

    // 1. Remove the new `cycle_groups` field to simulate an old config
    if let Some(obj) = json_value.as_object_mut() {
        obj.remove("cycle_groups");

        // 2. Inject legacy fields
        obj.insert(
            "hotkey_cycle_group".to_string(),
            serde_json::json!(["A", "B"]),
        );
        // We need to match the actual serialization format of HotkeyBinding, or mostly likely just "keys" if that's how it's defined
        // Based on HotkeyBinding usage elsewhere, it likely serializes to a struct.
        // Let's create a binding object.
        // Assuming HotkeyBinding deserialization is robust or standard.
        // If HotkeyBinding is complex, we can use serde_json::to_value on a real binding.
        let dummy_binding = crate::config::HotkeyBinding::new(15, false, false, false, false); // Tab key?

        obj.insert(
            "hotkey_cycle_forward".to_string(),
            serde_json::to_value(&dummy_binding).unwrap(),
        );
        obj.insert(
            "hotkey_cycle_backward".to_string(),
            serde_json::to_value(&dummy_binding).unwrap(),
        );
    }

    let profile = crate::config::migration::read_profile(json_value)
        .expect("Failed to deserialize legacy profile");

    // Verify migration
    assert_eq!(profile.cycle_groups.len(), 1);
    let group = &profile.cycle_groups[0];
    assert_eq!(group.name, "Default");
    assert_eq!(group.cycle_list.len(), 2);
    assert_eq!(group.cycle_list[0], CycleSlot::Eve("A".to_string()));
    assert_eq!(group.cycle_list[1], CycleSlot::Eve("B".to_string()));
    assert!(group.hotkey_forward.is_some());
    assert!(group.hotkey_backward.is_some());
}

#[test]
fn test_filesystem_roundtrip() {
    let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
    let config_path = temp_dir.path().join("config.json");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::write(&config_path, b"{}").expect("Failed to create existing config");
        fs::set_permissions(&config_path, fs::Permissions::from_mode(0o640))
            .expect("Failed to set config permissions");
    }

    let mut config = Config::default();
    config.global.selected_profile = "filesystem_test".to_string();
    config.profiles[0].profile_name = "filesystem_test".to_string();

    // Save to isolated path
    config
        .save_to(&config_path)
        .expect("Failed to save config to temp path");
    assert!(config_path.exists());

    let saved = fs::read(&config_path).expect("Failed to read saved config");
    let saved_config: Config =
        serde_json::from_slice(&saved).expect("Saved config was not complete JSON");
    assert_eq!(saved_config.global.selected_profile, "filesystem_test");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&config_path).unwrap().permissions().mode() & 0o777,
            0o640
        );
    }

    assert_eq!(fs::read_dir(temp_dir.path()).unwrap().count(), 1);

    // Load from isolated path
    let loaded = Config::load_from(&config_path).expect("Failed to load config from temp path");
    assert_eq!(loaded.global.selected_profile, "filesystem_test");
}

#[test]
fn save_atomically_replaces_existing_file() {
    use std::io::{Read, Seek};

    let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
    let config_path = temp_dir.path().join("config.json");

    let mut old_config = Config::default();
    old_config.global.selected_profile = "old".to_string();
    old_config.profiles[0].profile_name = "old".to_string();
    old_config.save_to(&config_path).unwrap();
    let old_contents = fs::read(&config_path).unwrap();
    let mut old_handle = fs::File::open(&config_path).unwrap();

    let mut new_config = old_config;
    new_config.global.selected_profile = "new".to_string();
    new_config.profiles[0].profile_name = "new".to_string();
    new_config.save_to(&config_path).unwrap();

    old_handle.rewind().unwrap();
    let mut contents_from_old_handle = Vec::new();
    old_handle
        .read_to_end(&mut contents_from_old_handle)
        .unwrap();
    assert_eq!(contents_from_old_handle, old_contents);

    let loaded = Config::load_from(&config_path).unwrap();
    assert_eq!(loaded.global.selected_profile, "new");
    assert_eq!(fs::read_dir(temp_dir.path()).unwrap().count(), 1);
}

#[test]
fn save_cleans_temporary_file_after_failed_replacement() {
    let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
    let config_path = temp_dir.path().join("config.json");
    fs::create_dir(&config_path).unwrap();
    fs::write(config_path.join("marker"), b"unchanged").unwrap();

    Config::default()
        .save_to(&config_path)
        .expect_err("Replacing a non-empty directory must fail");

    assert_eq!(fs::read(config_path.join("marker")).unwrap(), b"unchanged");
    assert_eq!(fs::read_dir(temp_dir.path()).unwrap().count(), 1);
}

#[test]
fn test_default_config_creation() {
    let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
    let config_path = temp_dir
        .path()
        .join("nested")
        .join("non_existent_config.json");

    assert!(!config_path.exists());

    // Should create default file
    let loaded = Config::load_from(&config_path).expect("Failed to load/create default config");

    assert!(config_path.exists());
    assert_eq!(
        loaded.global.selected_profile,
        crate::common::constants::defaults::behavior::PROFILE_NAME
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&config_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}
#[test]
fn preview_hiding_json_defaults_and_round_trips() {
    let profile = Profile::default();
    assert!(!profile.thumbnail_hide_when_single_client);
    assert!(!profile.thumbnail_hide_active);
    let mut old = serde_json::to_value(&profile).unwrap();
    old.as_object_mut()
        .unwrap()
        .remove("thumbnail_hide_when_single_client");
    old.as_object_mut().unwrap().remove("thumbnail_hide_active");
    let restored = crate::config::migration::read_profile(old.clone()).unwrap();
    assert!(!restored.thumbnail_hide_when_single_client && !restored.thumbnail_hide_active);
    for single in [false, true] {
        for active in [false, true] {
            let profile = Profile {
                thumbnail_hide_when_single_client: single,
                thumbnail_hide_active: active,
                ..profile.clone()
            };
            let json = serde_json::to_value(&profile).unwrap();
            assert_eq!(json["thumbnail_hide_when_single_client"], single);
            assert_eq!(json["thumbnail_hide_active"], active);
            let restored = crate::config::migration::read_profile(json).unwrap();
            assert_eq!(restored.thumbnail_hide_when_single_client, single);
            assert_eq!(restored.thumbnail_hide_active, active);
        }
    }
    for key in ["thumbnail_hide_when_single_client", "thumbnail_hide_active"] {
        let mut invalid = old.clone();
        invalid[key] = serde_json::json!("true");
        assert!(crate::config::migration::read_profile(invalid).is_err());
    }
}
