use std::collections::{HashMap, HashSet};

use ipc_channel::ipc::{IpcReceiver, IpcSender};
use serde::{Deserialize, Serialize};

use crate::common::types::{Dimensions, Position, SourceIdentity};
use crate::config::DaemonConfig;

/// Spatial state for one thumbnail, reported by the Daemon in batches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ThumbnailSpatialUpdate {
    pub source: SourceIdentity,
    pub position: Position,
    pub dimensions: Dimensions,
}

impl ThumbnailSpatialUpdate {
    pub fn new(source: SourceIdentity, position: Position, dimensions: Dimensions) -> Self {
        Self {
            source,
            position,
            dimensions,
        }
    }
}

/// What a daemon learned while it ran and its successor cannot find out by itself.
///
/// The Manager only passes it on. It is not configuration and is never saved.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMemory {
    /// The character each EVE client window shows, or last showed before it logged out.
    pub characters: HashMap<u32, String>,
    /// Sources skipped with the Toggle Skip hotkey.
    pub skipped: HashSet<SourceIdentity>,
}

/// Messages sent from Manager to Daemon
#[derive(Debug, Serialize, Deserialize)]
pub enum ConfigMessage {
    /// Complete configuration snapshot used only during daemon startup.
    ///
    /// Config-derived runtime resources such as cycle state and hotkey listeners are
    /// constructed from this payload. Applying later configuration changes requires
    /// restarting the daemon and sending a new startup snapshot.
    InitialConfig(Box<DaemonConfig>, SessionMemory),

    /// Request a graceful daemon shutdown.
    ///
    /// The daemon should return from its event loop normally so X11 resources
    /// are released through existing Drop implementations.
    Shutdown,
}

/// Messages sent from Daemon to Manager
#[derive(Debug, Serialize, Deserialize)]
pub enum DaemonMessage {
    /// Log message from daemon
    Log {
        level: String,
        message: String,
    },
    /// New character window detected
    CharacterDetected {
        name: String,
        is_custom: bool,
    },
    /// Notification that a thumbnail's spatial state was detected or changed by the Daemon.
    ///
    /// The Manager applies the complete batch to its active profile and, when position auto-save
    /// is enabled, persists it. It never sends positions back: the Daemon owns live geometry, and
    /// a source identity can't address one preview when several windows share a custom alias.
    PositionsChanged {
        updates: Vec<ThumbnailSpatialUpdate>,
    },
    /// Daemon encountered an error
    Error(String),
    /// The shortcuts another application holds, sent when they change. Empty once all of them work.
    RefusedShortcuts(Vec<String>),
    /// Generic status update for the Manager UI
    Status(String),
    RequestProfileSwitch(String),
    /// Sent once, when the daemon is asked to shut down.
    SessionMemory(SessionMemory),
    /// Periodic heartbeat (optional)
    Heartbeat,
}

/// The bootstrap payload sent over the initial server channel.
/// Contains the Manager-to-Daemon command sender and Daemon-to-Manager status receiver.
pub type BootstrapMessage = (IpcSender<ConfigMessage>, IpcReceiver<DaemonMessage>);

#[cfg(test)]
mod tests {
    use ipc_channel::ipc::{self, IpcOneShotServer};

    use super::*;
    use crate::config::HotkeyBinding;
    use crate::config::profile::{CycleSlot, Profile};

    #[test]
    fn initial_config_round_trips_over_ipc() {
        let binding = HotkeyBinding::with_devices(
            15,
            true,
            false,
            false,
            false,
            vec!["keyboard".to_string()],
        );
        let mut profile = Profile {
            hotkey_toggle_previews: Some(binding.clone()),
            thumbnail_opacity: 73,
            ..Profile::default()
        };
        let cycle_group = profile
            .cycle_groups
            .first_mut()
            .expect("default profile should contain a cycle group");
        cycle_group
            .cycle_list
            .push(CycleSlot::Eve("Test Character".to_string()));
        cycle_group.hotkey_forward = Some(binding.clone());
        profile
            .character_hotkeys
            .insert("Test Character".to_string(), binding.clone());

        let mut profile_hotkeys = HashMap::new();
        profile_hotkeys.insert(binding.clone(), profile.profile_name.clone());

        let config = DaemonConfig {
            profile,
            profile_hotkeys,
            runtime_hidden: false,
        };
        let memory = SessionMemory {
            characters: HashMap::from([(7, "Alice".to_string())]),
            skipped: HashSet::from([SourceIdentity::custom("Browser")]),
        };
        let (sender, receiver) =
            ipc::channel::<ConfigMessage>().expect("config IPC channel should be created");

        sender
            .send(ConfigMessage::InitialConfig(
                Box::new(config),
                memory.clone(),
            ))
            .expect("initial config should serialize and send");

        let ConfigMessage::InitialConfig(received, received_memory) =
            receiver.recv().expect("initial config should be received")
        else {
            panic!("expected an initial config message");
        };
        assert_eq!(received_memory, memory);
        assert_eq!(
            received.profile.hotkey_toggle_previews.as_ref(),
            Some(&binding)
        );
        assert!(matches!(
            received
                .profile
                .cycle_groups
                .first()
                .and_then(|group| group.cycle_list.first()),
            Some(CycleSlot::Eve(name)) if name == "Test Character"
        ));
        assert_eq!(
            received
                .profile
                .cycle_groups
                .first()
                .and_then(|group| group.hotkey_forward.as_ref()),
            Some(&binding)
        );
        assert_eq!(
            received.profile.character_hotkeys.get("Test Character"),
            Some(&binding)
        );
        assert_eq!(
            received.profile_hotkeys.get(&binding),
            Some(&received.profile.profile_name)
        );
        assert_eq!(received.profile.thumbnail_opacity, 73);
    }

    #[test]
    fn spatial_update_batches_round_trip_over_ipc() {
        let updates = vec![
            ThumbnailSpatialUpdate::new(
                SourceIdentity::eve("EVE Character"),
                Position::new(10, 20),
                Dimensions::new(300, 200),
            ),
            ThumbnailSpatialUpdate::new(
                SourceIdentity::custom("Custom Source"),
                Position::new(-50, 125),
                Dimensions::new(640, 360),
            ),
        ];
        let (status_sender, status_receiver) =
            ipc::channel::<DaemonMessage>().expect("status IPC channel should be created");

        status_sender
            .send(DaemonMessage::PositionsChanged {
                updates: updates.clone(),
            })
            .expect("positions changed batch should be sent");
        let DaemonMessage::PositionsChanged {
            updates: received_status,
        } = status_receiver
            .recv()
            .expect("positions changed batch should be received")
        else {
            panic!("expected positions changed batch");
        };
        assert_eq!(received_status, updates);
    }

    #[test]
    fn bootstrap_channels_round_trip_over_one_shot_server() {
        let (server, server_name) = IpcOneShotServer::<BootstrapMessage>::new()
            .expect("one-shot IPC server should be created");
        let bootstrap_sender = IpcSender::connect(server_name)
            .expect("bootstrap sender should connect to the one-shot server");
        let (config_sender, config_receiver) =
            ipc::channel::<ConfigMessage>().expect("config IPC channel should be created");
        let (status_sender, status_receiver) =
            ipc::channel::<DaemonMessage>().expect("status IPC channel should be created");

        bootstrap_sender
            .send((config_sender, status_receiver))
            .expect("bootstrap channels should serialize and send");
        let (_, (accepted_config_sender, accepted_status_receiver)) = server
            .accept()
            .expect("bootstrap channels should be accepted");

        accepted_config_sender
            .send(ConfigMessage::Shutdown)
            .expect("accepted config sender should remain usable");
        assert!(matches!(
            config_receiver.recv(),
            Ok(ConfigMessage::Shutdown)
        ));

        status_sender
            .send(DaemonMessage::Heartbeat)
            .expect("status message should send through the transferred receiver");
        assert!(matches!(
            accepted_status_receiver.recv(),
            Ok(DaemonMessage::Heartbeat)
        ));
    }
    #[test]
    fn preview_hiding_options_round_trip_over_binary_ipc() {
        for single in [false, true] {
            for active in [false, true] {
                let config = DaemonConfig {
                    profile: Profile {
                        thumbnail_hide_not_focused: !single,
                        thumbnail_hide_when_single_client: single,
                        thumbnail_hide_active: active,
                        thumbnail_preserve_position_on_swap: !active,
                        thumbnail_opacity: 73,
                        ..Profile::default()
                    },
                    profile_hotkeys: HashMap::new(),
                    runtime_hidden: false,
                };
                let (tx, rx) = ipc::channel::<ConfigMessage>().unwrap();
                tx.send(ConfigMessage::InitialConfig(
                    Box::new(config),
                    SessionMemory::default(),
                ))
                .unwrap();
                let ConfigMessage::InitialConfig(received, _) = rx.recv().unwrap() else {
                    panic!("expected startup config");
                };
                assert_eq!(received.profile.thumbnail_hide_not_focused, !single);
                assert_eq!(received.profile.thumbnail_hide_when_single_client, single);
                assert_eq!(received.profile.thumbnail_hide_active, active);
                assert_eq!(
                    received.profile.thumbnail_preserve_position_on_swap,
                    !active
                );
                assert_eq!(received.profile.thumbnail_opacity, 73);
            }
        }
    }
}
