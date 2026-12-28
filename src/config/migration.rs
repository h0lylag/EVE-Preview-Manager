//! Reads profiles, including those that older versions wrote.

use serde::{Deserialize, Deserializer, de::Error};
use serde_json::{Map, Value, json};

use crate::config::profile::Profile;

/// The profiles of a configuration file.
pub(super) fn deserialize_profiles<'de, D>(deserializer: D) -> Result<Vec<Profile>, D::Error>
where
    D: Deserializer<'de>,
{
    let profiles = Vec::<Value>::deserialize(deserializer)?;
    let profiles = profiles.into_iter().map(read_profile);
    profiles.collect::<Result<_, _>>().map_err(D::Error::custom)
}

pub(super) fn read_profile(mut profile: Value) -> serde_json::Result<Profile> {
    if let Some(fields) = profile.as_object_mut() {
        bring_up_to_date(fields);
    }
    serde_json::from_value(profile)
}

fn bring_up_to_date(profile: &mut Map<String, Value>) {
    let is_set = |field: Option<&Value>| field.is_some_and(|value| !value.is_null());

    // A default position used to be in effect whenever there was one.
    let has_position = is_set(profile.get("thumbnail_default_position"));
    if !has_position {
        profile.remove("thumbnail_default_position");
    }
    if !is_set(profile.get("thumbnail_default_position_enabled")) {
        profile.insert(
            "thumbnail_default_position_enabled".into(),
            has_position.into(),
        );
    }

    // Older dev profiles could disable cycling while retaining append mode.
    if profile.get("hotkey_logged_out_unidentified_cycle") == Some(&json!(false)) {
        profile.insert(
            "hotkey_logged_out_unidentified_cycle_mode".into(),
            json!("separate_hotkeys"),
        );
    }

    // There used to be one cycle group, spread over the profile.
    if profile
        .get("cycle_groups")
        .is_none_or(|groups| *groups == json!([]))
    {
        let mut take = |field: &str| profile.remove(field).unwrap_or_default();
        let forward = take("hotkey_cycle_forward");
        let backward = take("hotkey_cycle_backward");
        let sources = profile.remove("hotkey_cycle_group").unwrap_or(json!([]));
        profile.insert(
            "cycle_groups".into(),
            json!([{
                "name": "Default",
                "cycle_list": sources,
                "hotkey_forward": forward,
                "hotkey_backward": backward,
            }]),
        );
    }

    let rules = profile.get("custom_windows").and_then(Value::as_array);
    let aliases = rules
        .into_iter()
        .flatten()
        .filter_map(|rule| rule["alias"].as_str());
    let aliases: Vec<String> = aliases.map(str::to_string).collect();

    // Cycle lists used to hold bare names, whatever they named.
    let groups = profile
        .get_mut("cycle_groups")
        .and_then(Value::as_array_mut);
    for group in groups.into_iter().flatten() {
        for field in ["cycle_list", "characters", "slots"] {
            let slots = group.get_mut(field).and_then(Value::as_array_mut);
            for slot in slots.into_iter().flatten() {
                if let Value::String(name) = slot {
                    let kind = if aliases.contains(name) {
                        "source"
                    } else {
                        "eve"
                    };
                    *slot = json!({ kind: name });
                }
            }
        }
    }

    // Custom sources used to share the pilots' map. The pilot stays: names can validly collide.
    for alias in aliases {
        let Some(settings) = profile
            .get("character_thumbnails")
            .and_then(|pilots| pilots.get(&alias))
            .cloned()
        else {
            continue;
        };
        let sources = profile
            .entry("custom_source_thumbnails")
            .or_insert_with(|| json!({}));
        if let Some(sources) = sources.as_object_mut() {
            sources.entry(alias).or_insert(settings);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::profile::{CycleSlot, LoggedOutUnidentifiedCycleMode};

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
                let profile = read_profile(value).unwrap();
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
                let reloaded = read_profile(saved).unwrap();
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

            let profile = read_profile(value).unwrap();
            assert_eq!(
                profile.cycle_groups[0].cycle_list,
                vec![
                    CycleSlot::Source("Browser".to_string()),
                    CycleSlot::Eve("Pilot".to_string()),
                    CycleSlot::Eve("Browser".to_string()),
                    CycleSlot::Source("Browser".to_string()),
                ]
            );
            let reloaded = read_profile(serde_json::to_value(&profile).unwrap()).unwrap();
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

        let profile = read_profile(value).unwrap();
        assert_eq!(
            profile.cycle_groups[0].cycle_list,
            vec![
                CycleSlot::Source("Browser".to_string()),
                CycleSlot::Eve("Pilot".to_string())
            ]
        );
    }
}
