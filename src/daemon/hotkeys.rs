//! Shortcut setup and cycle commands shared by the X11 and KWin backends.

use ipc_channel::ipc::IpcSender;
use tokio::sync::mpsc;
use tracing::{debug, error};

use super::cycle_state::{CycleActivation, CycleState};
use super::source_registry::{SourceKey, SourceRegistry};
use crate::common::ipc::DaemonMessage;
use crate::common::types::SourceIdentity;
use crate::config::{DaemonConfig, HotkeyBackendType, HotkeyBinding};
use crate::input::listener::{
    CycleDirection, FocusGate, HotkeyCommand, Shortcut, TimestampedCommand, report_input_problem,
};
use crate::input::{evdev_backend, x11_backend};

/// The shortcuts of the profile. Of two with the same keys, evdev uses the first and X11 the last.
pub(super) fn shortcuts(daemon_config: &DaemonConfig) -> Vec<Shortcut> {
    let profile = &daemon_config.profile;
    let mut shortcuts = Vec::new();
    let mut add = |binding: Option<&HotkeyBinding>, command: HotkeyCommand| {
        shortcuts.extend(binding.map(|binding| Shortcut {
            binding: binding.clone(),
            command,
        }));
    };

    use CycleDirection::{Backward, Forward};
    for group in &profile.cycle_groups {
        for (binding, direction) in [
            (&group.hotkey_forward, Forward),
            (&group.hotkey_backward, Backward),
        ] {
            let name = group.name.clone();
            add(
                binding.as_ref(),
                HotkeyCommand::CycleGroup { name, direction },
            );
        }
    }
    let unidentified_forward = &profile.hotkey_logged_out_unidentified_cycle_forward;
    let unidentified_backward = &profile.hotkey_logged_out_unidentified_cycle_backward;
    add(
        unidentified_forward.as_ref(),
        HotkeyCommand::CycleUnidentified(Forward),
    );
    add(
        unidentified_backward.as_ref(),
        HotkeyCommand::CycleUnidentified(Backward),
    );
    add(
        profile.hotkey_toggle_skip.as_ref(),
        HotkeyCommand::ToggleSkip,
    );
    add(
        profile.hotkey_toggle_previews.as_ref(),
        HotkeyCommand::TogglePreviews,
    );

    // Characters have their shortcut in or outside a cycle group. Sources with the same shortcut
    // take turns.
    let characters = profile
        .character_hotkeys
        .iter()
        .map(|(name, binding)| (binding, SourceIdentity::eve(name.clone())));
    let custom_sources = profile.custom_windows.iter().filter_map(|rule| {
        let binding = rule.hotkey.as_ref()?;
        Some((binding, SourceIdentity::custom(rule.alias.clone())))
    });
    let sources: Vec<_> = characters.chain(custom_sources).collect();
    for (binding, _) in &sources {
        let sharing = sources.iter().filter(|(other, _)| other == binding);
        add(
            Some(binding),
            HotkeyCommand::ActivateSources(sharing.map(|(_, source)| source.clone()).collect()),
        );
    }

    for (binding, name) in &daemon_config.profile_hotkeys {
        add(Some(binding), HotkeyCommand::SwitchProfile(name.clone()));
    }
    shortcuts
}

/// Start listening for the profile's shortcuts. A problem costs the shortcuts, not the previews.
pub(super) fn listen_for_shortcuts(
    daemon_config: &DaemonConfig,
    focus_gate: FocusGate,
    status_tx: &IpcSender<DaemonMessage>,
) -> mpsc::Receiver<TimestampedCommand> {
    let (sender, receiver) = mpsc::channel(32);
    let profile = &daemon_config.profile;
    let shortcuts = shortcuts(daemon_config);
    if shortcuts.is_empty() {
        debug!("No hotkeys configured - hotkey support disabled");
        return receiver;
    }
    match profile.hotkey_backend {
        HotkeyBackendType::X11 => x11_backend::spawn(
            sender,
            shortcuts,
            profile.hotkey_require_eve_focus,
            focus_gate,
            status_tx.clone(),
        ),
        HotkeyBackendType::Evdev => {
            debug!("Using evdev hotkey backend (requires input group membership)");
            let device = profile.hotkey_input_device.as_deref();
            if let Err(e) = evdev_backend::spawn(sender, shortcuts, device, status_tx) {
                evdev_backend::print_permission_error();
                report_input_problem(status_tx, format!("Shortcuts are not working: {e:#}"));
            }
        }
    }
    receiver
}

/// The source that a cycling or direct command switches to, moving the cycle position.
/// Other commands switch to nothing.
pub(super) fn cycle_target<K: SourceKey>(
    command: &HotkeyCommand,
    cycle: &mut CycleState<K>,
    sources: &SourceRegistry<K>,
) -> Option<CycleActivation<K>> {
    match command {
        HotkeyCommand::CycleGroup { name, direction } => {
            cycle.cycle_group(sources, name, *direction)
        }
        HotkeyCommand::CycleUnidentified(direction) => {
            cycle.cycle_unidentified(sources, *direction)
        }
        HotkeyCommand::ActivateSources(sharing) => cycle.activate_next_of(sources, sharing),
        HotkeyCommand::SwitchProfile(_)
        | HotkeyCommand::ToggleSkip
        | HotkeyCommand::TogglePreviews => None,
    }
}

/// Ask the Manager to switch to the named profile.
pub(super) fn request_profile_switch(name: &str, status_tx: &IpcSender<DaemonMessage>) {
    debug!(target_profile = %name, "Requesting profile switch via IPC");
    if let Err(e) = status_tx.send(DaemonMessage::RequestProfileSwitch(name.to_string())) {
        error!(error = %e, "Failed to send profile switch request to Manager");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::profile::{LoggedOutUnidentifiedCycleMode, Profile};
    use ipc_channel::ipc;
    use std::collections::HashMap;

    fn cycle_command(group: &str, direction: CycleDirection) -> HotkeyCommand {
        HotkeyCommand::CycleGroup {
            name: group.into(),
            direction,
        }
    }

    /// What setting up evdev shortcuts on `device` tells the Manager. The result does not depend
    /// on whether this machine lets the test read its input devices.
    fn evdev_setup_error(device: Option<&str>) -> Option<String> {
        let profile = Profile {
            hotkey_backend: crate::config::HotkeyBackendType::Evdev,
            hotkey_input_device: device.map(String::from),
            hotkey_toggle_skip: Some(HotkeyBinding::new(59, false, false, false, false)),
            ..Profile::default()
        };
        let config = DaemonConfig {
            profile,
            profile_hotkeys: HashMap::new(),
            runtime_hidden: false,
        };
        let (status_tx, status_rx) = ipc::channel().unwrap();
        let mut hotkeys = listen_for_shortcuts(
            &config,
            FocusGate::TrackedWindows(Default::default()),
            &status_tx,
        );
        // No listener thread holds the other end.
        assert_eq!(
            hotkeys.try_recv().unwrap_err(),
            mpsc::error::TryRecvError::Disconnected
        );
        match status_rx.try_recv() {
            Ok(DaemonMessage::Error(message)) => Some(message),
            _ => None,
        }
    }

    #[test]
    fn an_input_device_that_is_gone_is_reported_to_the_manager() {
        let message = evdev_setup_error(Some("no-such-device-event-kbd"))
            .expect("the Manager should be told");
        assert!(
            message.starts_with("Shortcuts are not working: "),
            "{message}"
        );
    }

    #[test]
    fn choosing_no_input_device_is_not_reported_as_a_problem() {
        assert_eq!(evdev_setup_error(None), None);
    }

    #[test]
    fn every_configured_shortcut_is_listed_in_order() {
        let key = |code| Some(HotkeyBinding::new(code, false, false, false, false));
        let mut config = DaemonConfig {
            profile: Profile::default(),
            profile_hotkeys: HashMap::new(),
            runtime_hidden: false,
        };
        assert_eq!(shortcuts(&config), []);

        config.profile_hotkeys = HashMap::from([(key(7).unwrap(), "Mining".to_string())]);
        let profile = &mut config.profile;
        profile.cycle_groups[0].hotkey_forward = key(1);
        profile.cycle_groups[0].hotkey_backward = key(2);
        profile.hotkey_logged_out_unidentified_cycle_forward = key(3);
        profile.hotkey_logged_out_unidentified_cycle_backward = key(4);
        profile.hotkey_toggle_skip = key(5);
        profile.hotkey_toggle_previews = key(6);
        let group = profile.cycle_groups[0].name.clone();
        let mut expected = vec![
            (1, cycle_command(&group, CycleDirection::Forward)),
            (2, cycle_command(&group, CycleDirection::Backward)),
            (3, HotkeyCommand::CycleUnidentified(CycleDirection::Forward)),
            (
                4,
                HotkeyCommand::CycleUnidentified(CycleDirection::Backward),
            ),
            (5, HotkeyCommand::ToggleSkip),
            (6, HotkeyCommand::TogglePreviews),
            (7, HotkeyCommand::SwitchProfile("Mining".to_string())),
        ];
        for mode in [
            LoggedOutUnidentifiedCycleMode::SeparateHotkeys,
            LoggedOutUnidentifiedCycleMode::AppendToGroups,
        ] {
            config.profile.hotkey_logged_out_unidentified_cycle_mode = mode;
            let listed: Vec<_> = shortcuts(&config)
                .into_iter()
                .map(|shortcut| (shortcut.binding.key_code, shortcut.command))
                .collect();
            assert_eq!(listed, expected);
        }

        config.profile.hotkey_logged_out_unidentified_cycle_forward = None;
        expected.remove(2);
        assert_eq!(shortcuts(&config).len(), expected.len());
    }

    #[test]
    fn sources_that_share_a_shortcut_take_turns() {
        use crate::config::profile::CustomWindowRule;
        let shared = HotkeyBinding::new(59, true, false, false, false);
        let own = HotkeyBinding::new(60, false, false, false, false);
        let custom = |alias: &str, hotkey| -> CustomWindowRule {
            let rule = serde_json::json!({ "alias": alias, "hotkey": hotkey });
            serde_json::from_value(rule).unwrap()
        };
        let config = DaemonConfig {
            profile: Profile {
                character_hotkeys: HashMap::from([("Alice".into(), shared.clone())]),
                custom_windows: vec![
                    custom("Browser", Some(shared.clone())),
                    custom("Notes", Some(own.clone())),
                    custom("Chat", None),
                ],
                ..Profile::default()
            },
            profile_hotkeys: HashMap::new(),
            runtime_hidden: false,
        };
        let listed = shortcuts(&config);
        let sources_of = |binding| {
            let shortcut = listed.iter().find(|shortcut| shortcut.binding == binding);
            shortcut.map(|shortcut| shortcut.command.clone())
        };
        assert_eq!(
            sources_of(shared),
            Some(HotkeyCommand::ActivateSources(vec![
                SourceIdentity::eve("Alice"),
                SourceIdentity::custom("Browser"),
            ]))
        );
        assert_eq!(
            sources_of(own),
            Some(HotkeyCommand::ActivateSources(vec![
                SourceIdentity::custom("Notes")
            ]))
        );
    }
}
