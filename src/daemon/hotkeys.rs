//! Hotkey listener setup and command handling shared by the X11 and KWin backends.

use std::collections::HashMap;
use std::thread::JoinHandle;

use ipc_channel::ipc::IpcSender;
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};

use super::cycle_state::{CycleActivation, CycleState, LoggedOutCycling};
use super::source_registry::{SourceKey, SourceRegistry};
use crate::common::ipc::DaemonMessage;
use crate::common::types::SourceIdentity;
use crate::config::profile::{LoggedOutUnidentifiedCycleMode, Profile};
use crate::config::{DaemonConfig, HotkeyBinding};
use crate::input::backend::FocusGate;
use crate::input::listener::{self, CycleCommand, TimestampedCommand};

/// Sources by the direct hotkey they share.
pub(super) type HotkeyGroups = HashMap<HotkeyBinding, Vec<SourceIdentity>>;

pub(super) struct HotkeyResources {
    #[allow(dead_code)]
    handle: Option<Vec<JoinHandle<()>>>,
    pub rx: mpsc::Receiver<TimestampedCommand>,
    pub groups: HotkeyGroups,
}

fn cycle_hotkeys(profile: &Profile) -> Vec<(CycleCommand, HotkeyBinding)> {
    let mut cycle_hotkeys: Vec<(CycleCommand, HotkeyBinding)> = profile
        .cycle_groups
        .iter()
        .flat_map(|g| {
            let mut hotkeys = Vec::new();
            if let Some(fwd) = &g.hotkey_forward {
                hotkeys.push((CycleCommand::Forward(g.name.clone()), fwd.clone()));
            }
            if let Some(bwd) = &g.hotkey_backward {
                hotkeys.push((CycleCommand::Backward(g.name.clone()), bwd.clone()));
            }
            hotkeys
        })
        .collect();

    if let Some(fwd) = &profile.hotkey_logged_out_unidentified_cycle_forward {
        cycle_hotkeys.push((CycleCommand::LoggedOutUnidentifiedForward, fwd.clone()));
    }
    if let Some(bwd) = &profile.hotkey_logged_out_unidentified_cycle_backward {
        cycle_hotkeys.push((CycleCommand::LoggedOutUnidentifiedBackward, bwd.clone()));
    }

    cycle_hotkeys
}

/// Start the profile's hotkey listener, when any hotkey is configured.
pub(super) fn setup(daemon_config: &DaemonConfig, focus_gate: FocusGate) -> HotkeyResources {
    // Create channel for hotkey thread → main loop
    let (hotkey_tx, hotkey_rx) = mpsc::channel(32);

    // Build direct-source hotkey listener list from all EVE character hotkeys.
    // This ensures detached characters still have their hotkeys registered.
    let mut source_hotkeys: Vec<_> = daemon_config
        .profile
        .character_hotkeys
        .values()
        .cloned()
        .collect();

    let profile_hotkeys: Vec<_> = daemon_config.profile_hotkeys.keys().cloned().collect();

    // Group typed sources by hotkey binding so one key can rotate through every
    // EVE character or custom source assigned to it.
    let mut hotkey_groups: HashMap<HotkeyBinding, Vec<SourceIdentity>> = HashMap::new();

    // Iterate over ALL defined character hotkeys, not just those in the cycle group.
    // This allows characters outside the cycle group to still be activated via hotkey.
    for (char_name, binding) in &daemon_config.profile.character_hotkeys {
        hotkey_groups
            .entry(binding.clone())
            .or_default()
            .push(SourceIdentity::eve(char_name.clone()));
    }

    // Include Custom Source hotkeys in the groups
    for rule in &daemon_config.profile.custom_windows {
        if let Some(binding) = &rule.hotkey {
            hotkey_groups
                .entry(binding.clone())
                .or_default()
                .push(SourceIdentity::custom(rule.alias.clone()));

            source_hotkeys.push(binding.clone());
        }
    }

    debug!(
        unique_hotkeys = hotkey_groups.len(),
        cycle_groups = daemon_config.profile.cycle_groups.len(),
        "Built direct-source hotkey groups"
    );

    // Debug: log each hotkey group
    for (binding, sources) in &hotkey_groups {
        debug!(
            binding = %binding.display_name(),
            sources = ?sources,
            "Hotkey group registered"
        );
    }

    // Spawn hotkey listener (start if any hotkeys configured: cycle or direct-source)
    let cycle_hotkeys = cycle_hotkeys(&daemon_config.profile);

    let has_cycle_keys = !cycle_hotkeys.is_empty();
    let has_direct_source_hotkeys = !source_hotkeys.is_empty();
    let has_profile_hotkeys = !profile_hotkeys.is_empty();
    let has_skip_key = daemon_config.profile.hotkey_toggle_skip.is_some();
    let has_toggle_previews_key = daemon_config.profile.hotkey_toggle_previews.is_some();

    let hotkey_handle = if has_cycle_keys
        || has_direct_source_hotkeys
        || has_profile_hotkeys
        || has_skip_key
        || has_toggle_previews_key
    {
        // Select backend based on functionality
        use crate::config::HotkeyBackendType;
        use crate::input::backend::{HotkeyBackend, HotkeyConfiguration};

        let hotkey_config = HotkeyConfiguration {
            cycle_hotkeys,
            character_hotkeys: source_hotkeys.clone(),
            profile_hotkeys: profile_hotkeys.clone(),
            toggle_skip_key: daemon_config.profile.hotkey_toggle_skip.clone(),
            toggle_previews_key: daemon_config.profile.hotkey_toggle_previews.clone(),
        };

        match daemon_config.profile.hotkey_backend {
            HotkeyBackendType::X11 => {
                debug!("Using X11 hotkey backend");
                match crate::input::x11_backend::X11Backend::spawn(
                    hotkey_tx,
                    hotkey_config,
                    daemon_config.profile.hotkey_input_device.clone(),
                    daemon_config.profile.hotkey_require_eve_focus,
                    focus_gate,
                ) {
                    Ok(handle) => {
                        debug!(
                            enabled = true,
                            backend = "x11",
                            has_cycle_keys = has_cycle_keys,
                            has_direct_source_hotkeys = has_direct_source_hotkeys,
                            has_profile_hotkeys = has_profile_hotkeys,
                            has_skip_key = has_skip_key,
                            has_toggle_previews_key = has_toggle_previews_key,
                            "Hotkey support enabled"
                        );
                        Some(handle)
                    }
                    Err(e) => {
                        error!(error = %e, backend = "x11", "Failed to start hotkey listener");
                        None
                    }
                }
            }
            HotkeyBackendType::Evdev => {
                info!("Using evdev hotkey backend (requires input group membership)");
                if !crate::input::evdev_backend::EvdevBackend::is_available() {
                    listener::print_permission_error();
                    None
                } else {
                    match crate::input::evdev_backend::EvdevBackend::spawn(
                        hotkey_tx,
                        hotkey_config,
                        daemon_config.profile.hotkey_input_device.clone(),
                        daemon_config.profile.hotkey_require_eve_focus,
                        focus_gate,
                    ) {
                        Ok(handle) => {
                            debug!(
                                enabled = true,
                                backend = "evdev",
                                has_cycle_keys = has_cycle_keys,
                                has_direct_source_hotkeys = has_direct_source_hotkeys,
                                has_profile_hotkeys = has_profile_hotkeys,
                                has_skip_key = has_skip_key,
                                has_toggle_previews_key = has_toggle_previews_key,
                                "Hotkey support enabled"
                            );
                            Some(handle)
                        }
                        Err(e) => {
                            error!(error = %e, backend = "evdev", "Failed to start hotkey listener");
                            listener::print_permission_error();
                            None
                        }
                    }
                }
            }
        }
    } else {
        info!("No hotkeys configured - hotkey support disabled");
        None
    };

    HotkeyResources {
        handle: hotkey_handle,
        rx: hotkey_rx,
        groups: hotkey_groups,
    }
}

/// Pick the source a cycling or direct-source command selects, moving the cycle position.
/// Other commands select nothing.
pub(super) fn cycle_target<K: SourceKey>(
    command: &CycleCommand,
    cycle: &mut CycleState<K>,
    sources: &SourceRegistry<K>,
    profile: &Profile,
    groups: &HotkeyGroups,
) -> Option<CycleActivation<K>> {
    let logged_out = if profile.hotkey_logged_out_cycle {
        LoggedOutCycling::IncludeRemembered
    } else {
        LoggedOutCycling::LiveOnly
    };
    let append_unidentified = profile.hotkey_logged_out_unidentified_cycle_mode
        == LoggedOutUnidentifiedCycleMode::AppendToGroups;
    let reset = profile.hotkey_cycle_reset_index;

    match command {
        CycleCommand::Forward(group) if append_unidentified => {
            cycle.cycle_forward_with_unidentified(sources, group, logged_out, reset)
        }
        CycleCommand::Forward(group) => cycle.cycle_forward(sources, group, logged_out, reset),
        CycleCommand::Backward(group) if append_unidentified => {
            cycle.cycle_backward_with_unidentified(sources, group, logged_out, reset)
        }
        CycleCommand::Backward(group) => cycle.cycle_backward(sources, group, logged_out, reset),
        CycleCommand::LoggedOutUnidentifiedForward => {
            cycle.cycle_unidentified_logged_out_forward(sources)
        }
        CycleCommand::LoggedOutUnidentifiedBackward => {
            cycle.cycle_unidentified_logged_out_backward(sources)
        }
        CycleCommand::CharacterHotkey(binding) => {
            debug!(binding = %binding.display_name(), "Received direct-source hotkey command");
            let Some(group) = groups.get(binding) else {
                warn!(
                    binding = %binding.display_name(),
                    available_groups = groups.len(),
                    "Direct-source hotkey binding not found in groups - this shouldn't happen!"
                );
                return None;
            };
            debug!(binding = %binding.display_name(), group = ?group, "Found hotkey group");
            cycle.activate_next_in_group(sources, group, logged_out)
        }
        CycleCommand::ProfileHotkey(_)
        | CycleCommand::ToggleSkip
        | CycleCommand::TogglePreviews => None,
    }
}

/// Ask the Manager to switch to the profile bound to `binding`.
pub(super) fn request_profile_switch(
    config: &DaemonConfig,
    binding: &HotkeyBinding,
    status_tx: &IpcSender<DaemonMessage>,
) {
    info!(binding = %binding.display_name(), "Received profile switch hotkey");
    let Some(profile_name) = config.profile_hotkeys.get(binding) else {
        return;
    };
    info!(target_profile = %profile_name, "Requesting profile switch via IPC");
    if let Err(e) = status_tx.send(DaemonMessage::RequestProfileSwitch(profile_name.clone())) {
        error!(error = %e, "Failed to send profile switch request to Manager");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unidentified_hotkeys_are_registered_in_both_modes() {
        for mode in [
            LoggedOutUnidentifiedCycleMode::SeparateHotkeys,
            LoggedOutUnidentifiedCycleMode::AppendToGroups,
        ] {
            let mut profile = Profile {
                hotkey_logged_out_unidentified_cycle_mode: mode,
                hotkey_logged_out_unidentified_cycle_forward: Some(HotkeyBinding::new(
                    16, false, false, false, false,
                )),
                hotkey_logged_out_unidentified_cycle_backward: Some(HotkeyBinding::new(
                    17, false, false, false, false,
                )),
                ..Profile::default()
            };
            profile.cycle_groups[0].hotkey_forward =
                Some(HotkeyBinding::new(18, false, false, false, false));
            let keys = cycle_hotkeys(&profile);
            assert_eq!(keys.len(), 3);
            assert!(
                matches!(&keys[0].0, CycleCommand::Forward(name) if name == &profile.cycle_groups[0].name)
            );
            assert!(matches!(
                keys[1].0,
                CycleCommand::LoggedOutUnidentifiedForward
            ));
            assert_eq!(
                Some(&keys[1].1),
                profile
                    .hotkey_logged_out_unidentified_cycle_forward
                    .as_ref()
            );
            assert!(matches!(
                keys[2].0,
                CycleCommand::LoggedOutUnidentifiedBackward
            ));
            assert_eq!(
                Some(&keys[2].1),
                profile
                    .hotkey_logged_out_unidentified_cycle_backward
                    .as_ref()
            );
            profile.hotkey_logged_out_unidentified_cycle_forward = None;
            let keys = cycle_hotkeys(&profile);
            assert_eq!(keys.len(), 2);
            assert_eq!(keys[1].0, CycleCommand::LoggedOutUnidentifiedBackward);
            profile.hotkey_logged_out_unidentified_cycle_backward = None;
            assert_eq!(cycle_hotkeys(&profile).len(), 1);
            profile.cycle_groups[0].hotkey_forward = None;
            assert!(cycle_hotkeys(&profile).is_empty());
        }
    }
}
