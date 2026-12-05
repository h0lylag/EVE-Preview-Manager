use serde::Deserialize;
use std::collections::HashMap;

use crate::common::types::{CharacterSettings, Position};
use crate::config::profile::{
    CustomWindowRule, CycleGroup, CycleSlot, HotkeyBackendType, LoggedOutUnidentifiedCycleMode,
    Profile, default_auto_save_thumbnail_positions, default_border_enabled, default_border_size,
    default_hotkey_backend, default_inactive_border_color, default_inactive_border_enabled,
    default_logged_out_unidentified_cycle_mode, default_preserve_thumbnail_position_on_swap,
    default_profile_name, default_show_logged_out_character_name, default_snap_threshold,
    default_text_font_family, default_thumbnail_enabled, default_thumbnail_height,
    default_thumbnail_width,
};

// Keep legacy strings distinct until the profile's custom rules are available.
#[derive(Deserialize)]
#[serde(untagged)]
enum CycleSlotHelper {
    Legacy(String),
    Typed(CycleSlot),
}

#[derive(Deserialize)]
struct CycleGroupHelper {
    name: String,
    #[serde(default, alias = "characters", alias = "slots")]
    cycle_list: Vec<CycleSlotHelper>,
    hotkey_forward: Option<crate::config::HotkeyBinding>,
    hotkey_backward: Option<crate::config::HotkeyBinding>,
}

fn migrate_legacy_slot(name: String, rules: &[CustomWindowRule]) -> CycleSlot {
    if rules.iter().any(|rule| rule.alias == name) {
        CycleSlot::Source(name)
    } else {
        CycleSlot::Eve(name)
    }
}

/// Helper struct for migration during deserialization
#[derive(Deserialize)]
struct ProfileHelper {
    #[serde(default = "default_profile_name")]
    profile_name: String,
    #[serde(default)]
    profile_description: String,
    #[serde(default = "default_thumbnail_width")]
    thumbnail_default_width: u16,
    #[serde(default = "default_thumbnail_height")]
    thumbnail_default_height: u16,
    #[serde(default)]
    thumbnail_default_position_enabled: Option<bool>,
    #[serde(default)]
    thumbnail_default_position: Option<Position>,
    #[serde(default = "default_thumbnail_enabled")]
    thumbnail_enabled: bool,
    thumbnail_opacity: u8,
    #[serde(default = "default_border_enabled", alias = "thumbnail_border")]
    thumbnail_active_border: bool,
    #[serde(alias = "thumbnail_border_size")]
    thumbnail_active_border_size: u16,
    #[serde(alias = "thumbnail_border_color")]
    thumbnail_active_border_color: String,
    #[serde(default = "default_inactive_border_enabled")]
    thumbnail_inactive_border: bool,
    #[serde(
        alias = "thumbnail_inactive_border_size",
        default = "default_border_size"
    )]
    thumbnail_inactive_border_size: u16,
    #[serde(default = "default_inactive_border_color")]
    thumbnail_inactive_border_color: String,
    thumbnail_text_size: u16,
    thumbnail_text_x: i16,
    thumbnail_text_y: i16,
    #[serde(default = "default_text_font_family")]
    thumbnail_text_font: String,
    thumbnail_text_color: String,
    #[serde(default = "default_auto_save_thumbnail_positions")]
    thumbnail_auto_save_position: bool,
    #[serde(default = "default_snap_threshold")]
    thumbnail_snap_threshold: u16,
    #[serde(default)]
    thumbnail_hide_not_focused: bool,
    #[serde(default)]
    thumbnail_hide_when_single_client: bool,
    #[serde(default)]
    thumbnail_hide_active: bool,
    #[serde(default = "default_preserve_thumbnail_position_on_swap")]
    thumbnail_preserve_position_on_swap: bool,
    #[serde(default = "default_show_logged_out_character_name")]
    thumbnail_show_logged_out_character_name: bool,
    #[serde(default)]
    thumbnail_pixmap_render_path: bool,
    #[serde(default)]
    client_minimize_on_switch: bool,
    #[serde(default)]
    client_minimize_show_overlay: bool,
    #[serde(default = "default_hotkey_backend")]
    hotkey_backend: HotkeyBackendType,
    #[serde(default)]
    hotkey_input_device: Option<String>,
    #[serde(default)]
    hotkey_logged_out_cycle: bool,
    // Read-only migration flag; current profiles use the cycle mode alone.
    #[serde(default)]
    hotkey_logged_out_unidentified_cycle: Option<bool>,
    #[serde(default = "default_logged_out_unidentified_cycle_mode")]
    hotkey_logged_out_unidentified_cycle_mode: LoggedOutUnidentifiedCycleMode,
    #[serde(default)]
    hotkey_logged_out_unidentified_cycle_forward: Option<crate::config::HotkeyBinding>,
    #[serde(default)]
    hotkey_logged_out_unidentified_cycle_backward: Option<crate::config::HotkeyBinding>,
    #[serde(default)]
    hotkey_require_eve_focus: bool,
    #[serde(default)]
    hotkey_cycle_reset_index: bool,
    #[serde(default)]
    hotkey_profile_switch: Option<crate::config::HotkeyBinding>,
    #[serde(default)]
    hotkey_toggle_skip: Option<crate::config::HotkeyBinding>,
    #[serde(default)]
    hotkey_toggle_previews: Option<crate::config::HotkeyBinding>,
    #[serde(default)]
    character_hotkeys: HashMap<String, crate::config::HotkeyBinding>,
    #[serde(default)]
    character_thumbnails: HashMap<String, CharacterSettings>,
    // New field for custom source storage
    #[serde(default)]
    custom_source_thumbnails: HashMap<String, CharacterSettings>,
    #[serde(default)]
    custom_windows: Vec<CustomWindowRule>,

    // New field
    #[serde(default)]
    cycle_groups: Vec<CycleGroupHelper>,

    // Legacy fields for migration
    #[serde(default)]
    hotkey_cycle_forward: Option<crate::config::HotkeyBinding>,
    #[serde(default)]
    hotkey_cycle_backward: Option<crate::config::HotkeyBinding>,
    #[serde(default)]
    hotkey_cycle_group: Vec<String>,
}

impl From<ProfileHelper> for Profile {
    fn from(helper: ProfileHelper) -> Self {
        let mut cycle_groups: Vec<CycleGroup> = helper
            .cycle_groups
            .into_iter()
            .map(|group| CycleGroup {
                name: group.name,
                cycle_list: group
                    .cycle_list
                    .into_iter()
                    .map(|slot| match slot {
                        CycleSlotHelper::Legacy(name) => {
                            migrate_legacy_slot(name, &helper.custom_windows)
                        }
                        CycleSlotHelper::Typed(slot) => slot,
                    })
                    .collect(),
                hotkey_forward: group.hotkey_forward,
                hotkey_backward: group.hotkey_backward,
            })
            .collect();

        // Migration logic:
        // If we have legacy fields but no cycle groups, create a "Default" group from them
        if cycle_groups.is_empty()
            && (!helper.hotkey_cycle_group.is_empty()
                || helper.hotkey_cycle_forward.is_some()
                || helper.hotkey_cycle_backward.is_some())
        {
            cycle_groups.push(CycleGroup {
                name: "Default".to_string(),
                cycle_list: helper
                    .hotkey_cycle_group
                    .into_iter()
                    .map(|name| migrate_legacy_slot(name, &helper.custom_windows))
                    .collect(),
                hotkey_forward: helper.hotkey_cycle_forward,
                hotkey_backward: helper.hotkey_cycle_backward,
            });
        }

        // Ensure at least one group exists
        if cycle_groups.is_empty() {
            cycle_groups.push(CycleGroup::default_group());
        }

        // Preserve EVE entries while copying legacy custom source positions when needed.
        let character_thumbnails = helper.character_thumbnails;
        let mut custom_source_thumbnails = helper.custom_source_thumbnails;

        let custom_aliases: Vec<String> = helper
            .custom_windows
            .iter()
            .map(|w| w.alias.clone())
            .collect();

        // Copy legacy custom source positions if they were saved in the old
        // character map, but never remove the EVE entry: names can validly collide.
        for key in character_thumbnails
            .keys()
            .filter(|k| custom_aliases.contains(k))
        {
            if !custom_source_thumbnails.contains_key(key)
                && let Some(val) = character_thumbnails.get(key)
            {
                custom_source_thumbnails.insert(key.clone(), val.clone());
            }
        }

        Profile {
            profile_name: helper.profile_name,
            profile_description: helper.profile_description,
            thumbnail_default_width: helper.thumbnail_default_width,
            thumbnail_default_height: helper.thumbnail_default_height,
            thumbnail_default_position_enabled: helper
                .thumbnail_default_position_enabled
                .unwrap_or_else(|| helper.thumbnail_default_position.is_some()),
            thumbnail_default_position: helper.thumbnail_default_position.unwrap_or_default(),
            thumbnail_enabled: helper.thumbnail_enabled,
            thumbnail_opacity: helper.thumbnail_opacity,
            thumbnail_active_border: helper.thumbnail_active_border,
            thumbnail_active_border_size: helper.thumbnail_active_border_size,
            thumbnail_active_border_color: helper.thumbnail_active_border_color,
            thumbnail_inactive_border: helper.thumbnail_inactive_border,
            thumbnail_inactive_border_size: helper.thumbnail_inactive_border_size,
            thumbnail_inactive_border_color: helper.thumbnail_inactive_border_color,
            thumbnail_text_size: helper.thumbnail_text_size,
            thumbnail_text_x: helper.thumbnail_text_x,
            thumbnail_text_y: helper.thumbnail_text_y,
            thumbnail_text_font: helper.thumbnail_text_font,
            thumbnail_text_color: helper.thumbnail_text_color,
            thumbnail_auto_save_position: helper.thumbnail_auto_save_position,
            thumbnail_snap_threshold: helper.thumbnail_snap_threshold,
            thumbnail_hide_not_focused: helper.thumbnail_hide_not_focused,
            thumbnail_hide_when_single_client: helper.thumbnail_hide_when_single_client,
            thumbnail_hide_active: helper.thumbnail_hide_active,
            thumbnail_preserve_position_on_swap: helper.thumbnail_preserve_position_on_swap,
            thumbnail_show_logged_out_character_name: helper
                .thumbnail_show_logged_out_character_name,
            thumbnail_pixmap_render_path: helper.thumbnail_pixmap_render_path,
            client_minimize_on_switch: helper.client_minimize_on_switch,
            client_minimize_show_overlay: helper.client_minimize_show_overlay,
            hotkey_backend: helper.hotkey_backend,
            hotkey_input_device: helper.hotkey_input_device,
            hotkey_logged_out_cycle: helper.hotkey_logged_out_cycle,
            // Older dev profiles could disable cycling while retaining append mode.
            hotkey_logged_out_unidentified_cycle_mode: if helper
                .hotkey_logged_out_unidentified_cycle
                == Some(false)
            {
                LoggedOutUnidentifiedCycleMode::SeparateHotkeys
            } else {
                helper.hotkey_logged_out_unidentified_cycle_mode
            },
            hotkey_logged_out_unidentified_cycle_forward: helper
                .hotkey_logged_out_unidentified_cycle_forward,
            hotkey_logged_out_unidentified_cycle_backward: helper
                .hotkey_logged_out_unidentified_cycle_backward,
            hotkey_require_eve_focus: helper.hotkey_require_eve_focus,
            hotkey_cycle_reset_index: helper.hotkey_cycle_reset_index,
            hotkey_profile_switch: helper.hotkey_profile_switch,
            hotkey_toggle_skip: helper.hotkey_toggle_skip,
            hotkey_toggle_previews: helper.hotkey_toggle_previews,
            cycle_groups, // Use the migrated or valid groups
            character_hotkeys: helper.character_hotkeys,
            character_thumbnails,
            custom_source_thumbnails,
            custom_windows: helper.custom_windows,
        }
    }
}

// Custom implementation to support both flexible JSON and strict binary IPC formats.
impl<'de> Deserialize<'de> for Profile {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        if deserializer.is_human_readable() {
            // Use ProfileHelper for JSON migration and flexibility
            ProfileHelper::deserialize(deserializer).map(Profile::from)
        } else {
            // Use the strict binary structure for IPC (matches Serialize output).
            #[derive(Deserialize)]
            struct ProfileBinary {
                pub profile_name: String,
                #[serde(default)]
                pub profile_description: String,
                #[serde(default = "default_thumbnail_width")]
                pub thumbnail_default_width: u16,
                #[serde(default = "default_thumbnail_height")]
                pub thumbnail_default_height: u16,
                #[serde(default)]
                pub thumbnail_default_position_enabled: bool,
                #[serde(default)]
                pub thumbnail_default_position: Position,
                #[serde(default = "default_thumbnail_enabled")]
                pub thumbnail_enabled: bool,
                pub thumbnail_opacity: u8,
                #[serde(default = "default_border_enabled", alias = "thumbnail_border")]
                pub thumbnail_active_border: bool,
                #[serde(alias = "thumbnail_border_size")]
                pub thumbnail_active_border_size: u16,
                #[serde(alias = "thumbnail_border_color")]
                pub thumbnail_active_border_color: String,
                #[serde(default = "default_inactive_border_enabled")]
                pub thumbnail_inactive_border: bool,
                #[serde(
                    alias = "thumbnail_inactive_border_size",
                    default = "default_border_size"
                )]
                pub thumbnail_inactive_border_size: u16,
                #[serde(default = "default_inactive_border_color")]
                pub thumbnail_inactive_border_color: String,
                pub thumbnail_text_size: u16,
                pub thumbnail_text_x: i16,
                pub thumbnail_text_y: i16,
                #[serde(default = "default_text_font_family")]
                pub thumbnail_text_font: String,
                pub thumbnail_text_color: String,
                #[serde(default = "default_auto_save_thumbnail_positions")]
                pub thumbnail_auto_save_position: bool,
                #[serde(default = "default_snap_threshold")]
                pub thumbnail_snap_threshold: u16,
                #[serde(default)]
                pub thumbnail_hide_not_focused: bool,
                #[serde(default)]
                pub thumbnail_hide_when_single_client: bool,
                #[serde(default)]
                pub thumbnail_hide_active: bool,
                #[serde(default = "default_preserve_thumbnail_position_on_swap")]
                pub thumbnail_preserve_position_on_swap: bool,
                #[serde(default = "default_show_logged_out_character_name")]
                pub thumbnail_show_logged_out_character_name: bool,
                #[serde(default)]
                pub thumbnail_pixmap_render_path: bool,
                #[serde(default)]
                pub client_minimize_on_switch: bool,
                #[serde(default)]
                pub client_minimize_show_overlay: bool,
                #[serde(default = "default_hotkey_backend")]
                pub hotkey_backend: HotkeyBackendType,
                #[serde(default)]
                pub hotkey_input_device: Option<String>,
                #[serde(default)]
                pub cycle_groups: Vec<CycleGroupBinary>,
                #[serde(default)]
                pub hotkey_logged_out_cycle: bool,
                #[serde(default = "default_logged_out_unidentified_cycle_mode")]
                pub hotkey_logged_out_unidentified_cycle_mode: LoggedOutUnidentifiedCycleMode,
                #[serde(default)]
                pub hotkey_logged_out_unidentified_cycle_forward:
                    Option<crate::config::HotkeyBinding>,
                #[serde(default)]
                pub hotkey_logged_out_unidentified_cycle_backward:
                    Option<crate::config::HotkeyBinding>,
                #[serde(default)]
                pub hotkey_require_eve_focus: bool,
                #[serde(default)]
                pub hotkey_cycle_reset_index: bool,
                #[serde(default)]
                pub hotkey_profile_switch: Option<crate::config::HotkeyBinding>,
                #[serde(default)]
                pub hotkey_toggle_skip: Option<crate::config::HotkeyBinding>,
                #[serde(default)]
                pub hotkey_toggle_previews: Option<crate::config::HotkeyBinding>,
                #[serde(default)]
                pub character_hotkeys: HashMap<String, crate::config::HotkeyBinding>,
                #[serde(default)]
                pub character_thumbnails: HashMap<String, CharacterSettings>,
                #[serde(default)]
                pub custom_source_thumbnails: HashMap<String, CharacterSettings>,
                #[serde(default)]
                pub custom_windows: Vec<CustomWindowRule>,
            }

            #[derive(Deserialize)]
            pub struct CycleGroupBinary {
                pub name: String,
                pub cycle_list: Vec<CycleSlotBinary>,
                pub hotkey_forward: Option<crate::config::HotkeyBinding>,
                pub hotkey_backward: Option<crate::config::HotkeyBinding>,
            }

            #[derive(Deserialize)]
            pub enum CycleSlotBinary {
                Eve(String),
                Source(String),
            }

            let p = ProfileBinary::deserialize(deserializer)?;

            // Convert binary cycle groups to standard CycleGroup
            let cycle_groups: Vec<CycleGroup> = p
                .cycle_groups
                .into_iter()
                .map(|g| CycleGroup {
                    name: g.name,
                    cycle_list: g
                        .cycle_list
                        .into_iter()
                        .map(|s| match s {
                            CycleSlotBinary::Eve(n) => crate::config::profile::CycleSlot::Eve(n),
                            CycleSlotBinary::Source(n) => {
                                crate::config::profile::CycleSlot::Source(n)
                            }
                        })
                        .collect(),
                    hotkey_forward: g.hotkey_forward,
                    hotkey_backward: g.hotkey_backward,
                })
                .collect();

            Ok(Profile {
                profile_name: p.profile_name,
                profile_description: p.profile_description,
                thumbnail_default_width: p.thumbnail_default_width,
                thumbnail_default_height: p.thumbnail_default_height,
                thumbnail_default_position_enabled: p.thumbnail_default_position_enabled,
                thumbnail_default_position: p.thumbnail_default_position,
                thumbnail_enabled: p.thumbnail_enabled,
                thumbnail_opacity: p.thumbnail_opacity,
                thumbnail_active_border: p.thumbnail_active_border,
                thumbnail_active_border_size: p.thumbnail_active_border_size,
                thumbnail_active_border_color: p.thumbnail_active_border_color,
                thumbnail_inactive_border: p.thumbnail_inactive_border,
                thumbnail_inactive_border_size: p.thumbnail_inactive_border_size,
                thumbnail_inactive_border_color: p.thumbnail_inactive_border_color,
                thumbnail_text_size: p.thumbnail_text_size,
                thumbnail_text_x: p.thumbnail_text_x,
                thumbnail_text_y: p.thumbnail_text_y,
                thumbnail_text_font: p.thumbnail_text_font,
                thumbnail_text_color: p.thumbnail_text_color,
                thumbnail_auto_save_position: p.thumbnail_auto_save_position,
                thumbnail_snap_threshold: p.thumbnail_snap_threshold,
                thumbnail_hide_not_focused: p.thumbnail_hide_not_focused,
                thumbnail_hide_when_single_client: p.thumbnail_hide_when_single_client,
                thumbnail_hide_active: p.thumbnail_hide_active,
                thumbnail_preserve_position_on_swap: p.thumbnail_preserve_position_on_swap,
                thumbnail_show_logged_out_character_name: p
                    .thumbnail_show_logged_out_character_name,
                thumbnail_pixmap_render_path: p.thumbnail_pixmap_render_path,
                client_minimize_on_switch: p.client_minimize_on_switch,
                client_minimize_show_overlay: p.client_minimize_show_overlay,
                hotkey_backend: p.hotkey_backend,
                hotkey_input_device: p.hotkey_input_device,
                cycle_groups,
                hotkey_logged_out_cycle: p.hotkey_logged_out_cycle,
                hotkey_logged_out_unidentified_cycle_mode: p
                    .hotkey_logged_out_unidentified_cycle_mode,
                hotkey_logged_out_unidentified_cycle_forward: p
                    .hotkey_logged_out_unidentified_cycle_forward,
                hotkey_logged_out_unidentified_cycle_backward: p
                    .hotkey_logged_out_unidentified_cycle_backward,
                hotkey_require_eve_focus: p.hotkey_require_eve_focus,
                hotkey_cycle_reset_index: p.hotkey_cycle_reset_index,
                hotkey_profile_switch: p.hotkey_profile_switch,
                hotkey_toggle_skip: p.hotkey_toggle_skip,
                hotkey_toggle_previews: p.hotkey_toggle_previews,
                character_hotkeys: p.character_hotkeys,
                character_thumbnails: p.character_thumbnails,
                custom_source_thumbnails: p.custom_source_thumbnails,
                custom_windows: p.custom_windows,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn pixmap_render_path_defaults_off_and_roundtrips() {
        assert!(!Profile::default().thumbnail_pixmap_render_path);

        let mut value = serde_json::to_value(Profile::default()).unwrap();
        value
            .as_object_mut()
            .unwrap()
            .remove("thumbnail_pixmap_render_path");

        let legacy_profile: Profile = serde_json::from_value(value.clone()).unwrap();
        assert!(!legacy_profile.thumbnail_pixmap_render_path);

        value["thumbnail_pixmap_render_path"] = json!(true);
        let enabled_profile: Profile = serde_json::from_value(value).unwrap();
        assert!(enabled_profile.thumbnail_pixmap_render_path);
    }

    #[test]
    fn unidentified_cycle_migrates_legacy_enable_flag() {
        for enabled in [None, Some(false), Some(true)] {
            for mode in [
                LoggedOutUnidentifiedCycleMode::SeparateHotkeys,
                LoggedOutUnidentifiedCycleMode::AppendToGroups,
            ] {
                let mut value = serde_json::to_value(Profile {
                    hotkey_logged_out_unidentified_cycle_mode: mode,
                    hotkey_logged_out_unidentified_cycle_forward: Some(
                        crate::config::HotkeyBinding::new(16, false, false, false, false),
                    ),
                    hotkey_logged_out_unidentified_cycle_backward: Some(
                        crate::config::HotkeyBinding::new(17, true, false, false, false),
                    ),
                    hotkey_logged_out_cycle: true,
                    hotkey_cycle_reset_index: true,
                    ..Profile::default()
                })
                .unwrap();
                if let Some(enabled) = enabled {
                    value["hotkey_logged_out_unidentified_cycle"] = json!(enabled);
                }
                let profile: Profile = serde_json::from_value(value).unwrap();
                let expected = if enabled == Some(false) {
                    LoggedOutUnidentifiedCycleMode::SeparateHotkeys
                } else {
                    mode
                };
                assert_eq!(profile.hotkey_logged_out_unidentified_cycle_mode, expected);
                assert!(
                    profile
                        .hotkey_logged_out_unidentified_cycle_forward
                        .is_some()
                );
                let saved = serde_json::to_value(&profile).unwrap();
                assert!(saved.get("hotkey_logged_out_unidentified_cycle").is_none());
                let reloaded: Profile = serde_json::from_value(saved).unwrap();
                assert_eq!(reloaded.hotkey_logged_out_unidentified_cycle_mode, expected);
                // IPC uses the strict binary field order, unlike JSON migration.
                let (tx, rx) = ipc_channel::ipc::channel::<Profile>().unwrap();
                tx.send(reloaded).unwrap();
                let received = rx.recv().unwrap();
                assert_eq!(received.hotkey_logged_out_unidentified_cycle_mode, expected);
                assert_eq!(
                    serde_json::to_value(&received).unwrap(),
                    serde_json::to_value(&profile).unwrap()
                );
            }
        }
    }

    #[test]
    fn legacy_cycle_strings_migrate_without_changing_typed_entries() {
        for field in ["cycle_list", "characters", "slots"] {
            let mut value = serde_json::to_value(Profile::default()).unwrap();
            value["custom_windows"] = json!([{
                "alias": "Browser", "class_pattern": "firefox"
            }]);
            value["cycle_groups"] = json!([{
                "name": "Default",
                field: ["Browser", "Pilot", {"eve": "Browser"}, {"source": "Browser"}]
            }]);

            let profile: Profile = serde_json::from_value(value).unwrap();
            assert_eq!(
                profile.cycle_groups[0].cycle_list,
                vec![
                    CycleSlot::Source("Browser".to_string()),
                    CycleSlot::Eve("Pilot".to_string()),
                    CycleSlot::Eve("Browser".to_string()),
                    CycleSlot::Source("Browser".to_string()),
                ]
            );
            let reloaded: Profile =
                serde_json::from_value(serde_json::to_value(&profile).unwrap()).unwrap();
            assert_eq!(
                reloaded.cycle_groups[0].cycle_list,
                profile.cycle_groups[0].cycle_list
            );
        }
    }

    #[test]
    fn legacy_flat_cycle_list_resolves_custom_sources() {
        let mut value = serde_json::to_value(Profile::default()).unwrap();
        value["custom_windows"] = json!([{
            "alias": "Browser", "class_pattern": "firefox"
        }]);
        value["cycle_groups"] = json!([]);
        value["hotkey_cycle_group"] = json!(["Browser", "Pilot"]);

        let profile: Profile = serde_json::from_value(value).unwrap();
        assert_eq!(
            profile.cycle_groups[0].cycle_list,
            vec![
                CycleSlot::Source("Browser".to_string()),
                CycleSlot::Eve("Pilot".to_string())
            ]
        );
    }
}
