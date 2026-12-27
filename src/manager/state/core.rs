use std::collections::HashSet;
use std::process::Child;
use std::sync::mpsc::Receiver;
use std::time::Instant;

use anyhow::{Context, Result};
use tracing::{debug, error, info, warn};

use crate::common::constants::manager_ui::*;
use crate::common::ipc::{ConfigMessage, DaemonMessage};
use crate::common::types::{Position, SourceIdentity};
use crate::config::DaemonConfig;
use crate::config::profile::{Config, Profile};
use ipc_channel::ipc::{IpcReceiver, IpcSender};

use super::daemon::PendingLaunch;
use super::{DaemonStatus, StatusMessage};

/// Determines the behavior of `save_config`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveMode {
    /// Explicitly requested full save ("Save & Apply").
    /// Saves EVERYTHING currently in memory, including window positions.
    Explicit,
    /// Implicit save (e.g. Exit, Settings Change).
    /// Saves settings but REVERTS window positions to their last saved state
    /// if "Auto-Save" is disabled for the profile. Positions and sizes set in the editor are
    /// settings, and are saved.
    /// New or renamed identities without a saved match retain their current geometry.
    Implicit,
    /// Save only spatial fields for profiles with pending automatic position saves.
    AutoPositions,
    /// Save only spatial fields across all profiles, regardless of auto-save settings.
    Positions,
}

// Core application state shared between Manager and Tray
pub struct SharedState {
    pub config: Config,
    pub config_load_error: Option<String>,
    pub(super) config_path: std::path::PathBuf,
    pub debug_mode: bool,
    pub daemon: Option<Child>,
    pub daemon_status: DaemonStatus,
    pub last_health_check: Instant,
    pub status_message: Option<StatusMessage>,
    pub config_status_message: Option<StatusMessage>,
    pub settings_changed: bool,
    pub selected_profile_idx: usize,
    /// Consumed before profile editors render after a successful profile replacement.
    pub profile_editors_reload_pending: bool,
    pub should_quit: bool,
    pub last_save_attempt: Instant,
    pub(super) pending_position_save: bool,
    pub(super) spatial_dirty_profiles: HashSet<String>,
    /// Sources first seen through `PositionsChanged` and not yet saved, by profile name.
    /// An idle exit adds only these, so it never restores entries deleted from the file.
    pub(super) discovered_sources: HashSet<(String, SourceIdentity)>,

    /// What the running daemon was started with, plus the moves it has reported since.
    /// `None` until a child has received its configuration, and again once it is gone.
    pub(super) applied_config: Option<DaemonConfig>,
    /// The profiles as last loaded, saved or reported by a daemon. Only their positions and
    /// sizes are used: where `config` has another one, it was set in the editor since.
    pub(super) synced_profiles: Vec<Profile>,
    /// What to forget once the daemon that is starting is up. Decided when it gets its settings,
    /// because the profiles and the file can change before that.
    pub(super) dropped_moves: Vec<DroppedMoves>,

    // IPC
    pub ipc_config_tx: Option<IpcSender<ConfigMessage>>,
    pub ipc_status_rx: Option<IpcReceiver<DaemonMessage>>,
    pub(super) pending_launch: Option<PendingLaunch>,
    pub daemon_status_rx: Option<Receiver<DaemonMessage>>,

    // IPC health monitoring
    pub ipc_healthy: bool,
    pub last_heartbeat: Instant,
    pub missed_heartbeats: u32,
}

/// A profile whose unsaved moves the daemon that is starting doesn't show.
pub(super) struct DroppedMoves {
    /// Its geometry when the daemon got its settings. What still has it was not edited, saved or
    /// reported since.
    before: Profile,
    /// The same profile in the file at that time.
    saved: Profile,
}

/// Build what a daemon started now would receive. With automatic position saving off, geometry
/// saved in `disk` replaces unsaved moves, keeping current customizations and identities.
fn startup_config(config: &Config, disk: Option<&Config>) -> Result<DaemonConfig> {
    let mut profile = config
        .get_active_profile()
        .cloned()
        .context("The selected profile no longer exists")?;
    if !profile.thumbnail_auto_save_position
        && let Some(saved) = disk.and_then(|disk| {
            disk.profiles
                .iter()
                .find(|saved| saved.profile_name == profile.profile_name)
        })
    {
        info!("Auto-save disabled: using explicit disk positions for daemon startup");
        profile.restore_saved_thumbnail_spatial(saved);
    }

    // Profile switch shortcuts come from every profile.
    let profile_hotkeys = config
        .profiles
        .iter()
        .filter_map(|profile| {
            let binding = profile.hotkey_profile_switch.clone()?;
            Some((binding, profile.profile_name.clone()))
        })
        .collect();

    Ok(DaemonConfig {
        character_thumbnails: profile.character_thumbnails.clone(),
        custom_source_thumbnails: profile.custom_source_thumbnails.clone(),
        profile,
        profile_hotkeys,
        runtime_hidden: false,
    })
}

impl SharedState {
    #[cfg(test)]
    pub(crate) fn at_path(config: Config, path: &std::path::Path) -> Self {
        let mut state = Self::new(config, false);
        state.config_path = path.to_path_buf();
        state
    }

    pub fn validate_config(&self) -> Result<()> {
        self.config.validate_structure()?;

        self.config
            .validate_profile_names()
            .map_err(|err| anyhow::anyhow!(err))
            .context("Configuration has invalid profile names")?;

        self.config
            .validate_cycle_group_names()
            .map_err(|err| anyhow::anyhow!(err))?;

        if let Some(profile) = self.config.get_active_profile() {
            profile
                .validate_custom_source_aliases()
                .map_err(|err| anyhow::anyhow!(err))
                .with_context(|| {
                    format!(
                        "Profile '{}' has invalid custom source aliases",
                        profile.profile_name
                    )
                })?;
        }

        Ok(())
    }

    pub fn new(config: Config, debug_mode: bool) -> Self {
        let selected_profile_idx = config
            .profiles
            .iter()
            .position(|p| p.profile_name == config.global.selected_profile)
            .unwrap_or(0);

        Self {
            synced_profiles: config.profiles.clone(),
            dropped_moves: Vec::new(),
            config,
            config_load_error: None,
            config_path: Config::path(),
            debug_mode,
            daemon: None,
            daemon_status: DaemonStatus::Stopped,
            last_health_check: Instant::now(),
            status_message: None,
            config_status_message: None,
            settings_changed: false,
            selected_profile_idx,
            profile_editors_reload_pending: false,
            should_quit: false,
            last_save_attempt: Instant::now(),
            pending_position_save: false,
            spatial_dirty_profiles: HashSet::new(),
            discovered_sources: HashSet::new(),
            applied_config: None,

            ipc_config_tx: None,
            ipc_status_rx: None,
            pending_launch: None,
            daemon_status_rx: None,

            ipc_healthy: false,
            last_heartbeat: Instant::now(),
            missed_heartbeats: 0,
        }
    }

    /// Send the daemon's startup configuration snapshot.
    ///
    /// Success means the snapshot was transmitted over an active IPC command channel.
    pub fn send_initial_config_to_daemon(&mut self) -> Result<()> {
        self.validate_config()?;

        let tx = self
            .ipc_config_tx
            .as_ref()
            .context("Daemon IPC command channel is unavailable")?;
        // Refresh and profile switching must not revive stale settings, so only geometry
        // comes from disk. An unreadable file leaves the geometry in memory.
        let manual_positions = |profile: &&Profile| !profile.thumbnail_auto_save_position;
        let disk = if self.config.profiles.iter().any(|p| manual_positions(&p)) {
            Config::read_from(&self.config_path).ok()
        } else {
            None
        };
        let daemon_config = startup_config(&self.config, disk.as_ref())?;

        if let Err(e) = tx.send(ConfigMessage::InitialConfig(Box::new(
            daemon_config.clone(),
        ))) {
            error!(error = %e, "Failed to send initial config to daemon");
            return Err(anyhow::anyhow!(
                "Failed to send initial config to daemon: {}",
                e
            ));
        }
        self.applied_config = Some(daemon_config);
        let saved_profiles = disk.map(|disk| disk.profiles).unwrap_or_default();
        self.dropped_moves = self
            .config
            .profiles
            .iter()
            .filter(manual_positions)
            .filter_map(|profile| {
                let named = |other: &&Profile| other.profile_name == profile.profile_name;
                Some(DroppedMoves {
                    before: self.synced_profiles.iter().find(named)?.clone(),
                    saved: saved_profiles.iter().find(named)?.clone(),
                })
            })
            .collect();

        debug!("Sent initial config to daemon");
        Ok(())
    }

    /// A new daemon is up, so moves made under earlier ones and never saved are off the screen.
    /// Forget them here too, or a later save would bring them back. Until now they were kept,
    /// because a daemon can still fail after it got its settings.
    pub(super) fn forget_dropped_moves(&mut self) {
        let applied = self.applied_config.as_ref().map(|config| &config.profile);
        for DroppedMoves { before, saved } in std::mem::take(&mut self.dropped_moves) {
            let named = |other: &&mut Profile| other.profile_name == before.profile_name;
            let (Some(profile), Some(synced)) = (
                self.config.profiles.iter_mut().find(named),
                self.synced_profiles.iter_mut().find(named),
            ) else {
                continue;
            };
            // On screen is what the daemon was given and has reported since.
            let shown = applied
                .filter(|applied| applied.profile_name == before.profile_name)
                .unwrap_or(&saved);
            profile.restore_unedited_thumbnail_spatial(shown, &before);
            synced.restore_unedited_thumbnail_spatial(shown, &before);
            if profile.thumbnail_spatial_matches(&saved) {
                self.spatial_dirty_profiles.remove(&profile.profile_name);
            }
        }
    }

    pub fn save_config(&mut self, mode: SaveMode) -> Result<()> {
        self.persist_config(mode)?;

        self.config_status_message = Some(StatusMessage {
            text: "Configuration saved successfully".to_string(),
            color: COLOR_SUCCESS,
        });
        info!("Configuration saved to disk");
        Ok(())
    }

    /// Save on a clean exit. Pending setting edits keep the whole implicit save. Otherwise
    /// only automatic positions, sources discovered since the last save and the window size
    /// are patched into the file as it is now, so an idle Manager never writes back settings
    /// it loaded earlier. Sources already saved keep their saved geometry.
    pub fn save_on_exit(&mut self) -> Result<()> {
        if self.settings_changed {
            return self.save_config(SaveMode::Implicit);
        }
        if self.has_automatic_position_changes() {
            self.persist_config(SaveMode::AutoPositions)?;
        }
        if let Some(error) = &self.config_load_error {
            anyhow::bail!("{error}");
        }
        let mut disk_config = self.read_config_for_reload()?;
        let size = (
            self.config.global.window_width,
            self.config.global.window_height,
        );
        let global = &mut disk_config.global;
        let mut changed = (global.window_width, global.window_height) != size;
        (global.window_width, global.window_height) = size;
        for (profile_name, source) in &self.discovered_sources {
            let custom = source.kind.is_custom();
            let Some(settings) = self
                .config
                .profiles
                .iter()
                .find(|profile| profile.profile_name == *profile_name)
                .and_then(|profile| {
                    if custom {
                        profile.custom_source_thumbnails.get(&source.name)
                    } else {
                        profile.character_thumbnails.get(&source.name)
                    }
                })
            else {
                continue;
            };
            let Some(disk_profile) = disk_config
                .profiles
                .iter_mut()
                .find(|saved| saved.profile_name == *profile_name)
            else {
                continue;
            };
            let saved = if custom {
                &disk_profile.custom_source_thumbnails
            } else {
                &disk_profile.character_thumbnails
            };
            // An unsaved custom rule's geometry waits for the save that adds the rule.
            let unsaved_rule = custom
                && !disk_profile
                    .custom_windows
                    .iter()
                    .any(|rule| rule.alias == source.name);
            if saved.contains_key(&source.name) || unsaved_rule {
                continue;
            }
            changed |= disk_profile.update_thumbnail_spatial(
                source,
                Position::new(settings.x, settings.y),
                settings.dimensions,
            );
        }
        if changed {
            disk_config.save_to(&self.config_path)?;
        }
        self.discovered_sources.clear();
        Ok(())
    }

    pub fn has_unsaved_changes(&self) -> bool {
        self.settings_changed || !self.spatial_dirty_profiles.is_empty()
    }

    pub(super) fn has_automatic_position_changes(&self) -> bool {
        self.config.profiles.iter().any(|profile| {
            profile.thumbnail_auto_save_position
                && self.spatial_dirty_profiles.contains(&profile.profile_name)
        })
    }

    /// Persist Manager-owned configuration without sending a daemon command.
    /// Runtime application is handled by explicit daemon restart or narrow IPC deltas.
    pub(super) fn persist_config(&mut self, mode: SaveMode) -> Result<()> {
        if let Some(error) = &self.config_load_error {
            anyhow::bail!("{error}");
        }
        self.validate_config()?;
        let disk_config = self.read_config_for_reload()?;

        if matches!(mode, SaveMode::AutoPositions | SaveMode::Positions) {
            let mut config_to_save = disk_config;
            let mut saved_profiles = Vec::new();
            let mut geometry_changed = false;
            for profile in &self.config.profiles {
                if mode == SaveMode::AutoPositions
                    && (!profile.thumbnail_auto_save_position
                        || !self.spatial_dirty_profiles.contains(&profile.profile_name))
                {
                    continue;
                }
                let disk_profile = config_to_save
                    .profiles
                    .iter_mut()
                    .find(|saved| saved.profile_name == profile.profile_name)
                    .with_context(|| {
                        format!(
                            "Cannot save positions: profile '{}' is not saved",
                            profile.profile_name
                        )
                    })?;
                // Automatic saves store what is on the screen. Geometry edited here waits for an
                // explicit save, so it can still be discarded.
                let layout = match mode {
                    SaveMode::AutoPositions => self
                        .synced_profiles
                        .iter()
                        .find(|synced| synced.profile_name == profile.profile_name)
                        .unwrap_or(profile),
                    _ => profile,
                };
                for (custom, thumbnails) in [
                    (false, &layout.character_thumbnails),
                    (true, &layout.custom_source_thumbnails),
                ] {
                    for (name, settings) in thumbnails {
                        if custom
                            && !disk_profile.custom_source_thumbnails.contains_key(name)
                            && !disk_profile
                                .custom_windows
                                .iter()
                                .any(|rule| rule.alias == *name)
                        {
                            // An unsaved rule's geometry waits in memory for the explicit save
                            // that persists the rule; it must not block every other source.
                            if mode == SaveMode::AutoPositions {
                                continue;
                            }
                            anyhow::bail!(
                                "Cannot save positions: custom source '{name}' in profile '{}' is not saved",
                                profile.profile_name
                            );
                        }
                        let source = if custom {
                            SourceIdentity::custom(name)
                        } else {
                            SourceIdentity::eve(name)
                        };
                        geometry_changed |= disk_profile.update_thumbnail_spatial(
                            &source,
                            Position::new(settings.x, settings.y),
                            settings.dimensions,
                        );
                    }
                }
                saved_profiles.push(profile.profile_name.clone());
            }
            // An automatic save with nothing new to store leaves the file alone; the tray
            // action keeps its unconditional write.
            if !saved_profiles.is_empty() && (geometry_changed || mode == SaveMode::Positions) {
                config_to_save.save_to(&self.config_path)?;
            }
            self.discovered_sources
                .retain(|(profile, _)| !saved_profiles.contains(profile));
            for name in saved_profiles {
                self.spatial_dirty_profiles.remove(&name);
                // These moves are saved now, so there is nothing left to forget.
                self.dropped_moves
                    .retain(|dropped| dropped.before.profile_name != name);
                let named = |profile: &&Profile| profile.profile_name == name;
                if mode == SaveMode::Positions
                    && let Some(saved) = self.config.profiles.iter().find(named)
                {
                    self.synced_profiles.retain(|synced| !named(&synced));
                    self.synced_profiles.push(saved.clone());
                }
            }
            self.pending_position_save = self.has_automatic_position_changes();
            return Ok(());
        }

        // Prepare config for saving
        // If mode is IMPLICIT (e.g. on exit or settings change),
        // we must ensure we don't accidentally persist transient window movements for profiles
        // that have "Auto Save Positions" disabled.
        let mut config_to_save = self.config.clone();

        if mode == SaveMode::Implicit {
            // Restore last explicitly saved positions from disk to prevent persistence of transient moves.
            for profile in config_to_save.profiles.iter_mut() {
                let named = |other: &&Profile| other.profile_name == profile.profile_name;
                if !profile.thumbnail_auto_save_position
                    && let Some(disk_profile) = disk_config.profiles.iter().find(named)
                    && let Some(synced) = self.synced_profiles.iter().find(named)
                {
                    profile.restore_unedited_thumbnail_spatial(disk_profile, synced);
                }
            }
        }

        // Write current state to disk. The Manager applies settings by restarting the daemon.
        config_to_save.save_to(&self.config_path)?;
        self.synced_profiles.clone_from(&self.config.profiles);
        if mode == SaveMode::Explicit {
            self.dropped_moves.clear();
        }

        // Keep the selected index aligned with the in-memory selected profile name.
        self.selected_profile_idx = self
            .config
            .profiles
            .iter()
            .position(|p| p.profile_name == self.config.global.selected_profile)
            .unwrap_or(0);

        self.settings_changed = false;
        self.pending_position_save = false;
        self.spatial_dirty_profiles.clear();
        self.discovered_sources.clear();
        debug!("Configuration persisted without daemon synchronization");
        Ok(())
    }

    pub fn switch_profile(&mut self, idx: usize) -> bool {
        if let Err(err) = self.validate_config() {
            warn!(error = ?err, "Profile switch blocked by invalid configuration");
            self.status_message = Some(StatusMessage {
                text: format!("Profile switch blocked: {err:#}"),
                color: STATUS_STOPPED,
            });
            return false;
        }

        let Some(profile) = self.config.profiles.get(idx) else {
            return false;
        };
        if let Err(err) = profile
            .validate_custom_source_aliases()
            .map_err(|err| anyhow::anyhow!(err))
            .with_context(|| {
                format!(
                    "Profile '{}' has invalid custom source aliases",
                    profile.profile_name
                )
            })
        {
            warn!(error = ?err, "Profile switch blocked by invalid target profile");
            self.status_message = Some(StatusMessage {
                text: format!("Profile switch blocked: {err:#}"),
                color: STATUS_STOPPED,
            });
            return false;
        }

        let profile_name = profile.profile_name.clone();
        info!(profile_idx = idx, profile_name = %profile_name, "Profile switch requested");

        let previous_profile_name = self.config.global.selected_profile.clone();
        let previous_profile_idx = self.selected_profile_idx;
        self.config.global.selected_profile = profile_name;
        self.selected_profile_idx = idx;

        // Save config with new selection
        if let Err(err) = self.save_config(SaveMode::Implicit) {
            error!(error = ?err, "Failed to save config after profile switch");
            self.config.global.selected_profile = previous_profile_name;
            self.selected_profile_idx = previous_profile_idx;

            let rollback_error = self.persist_config(SaveMode::Implicit).err();
            if let Some(rollback_error) = &rollback_error {
                error!(error = ?rollback_error, "Failed to restore profile selection on disk");
            }
            self.status_message = Some(StatusMessage {
                text: if let Some(rollback_error) = rollback_error {
                    format!(
                        "Profile switch failed: {err:#}; failed to restore previous selection: {rollback_error}"
                    )
                } else {
                    format!("Profile switch failed: {err:#}")
                },
                color: STATUS_STOPPED,
            });
            false
        } else {
            self.profile_editors_reload_pending = true;
            // Reload daemon with new profile
            self.reload_daemon_config();
            true
        }
    }

    fn read_config_for_reload(&mut self) -> Result<Config> {
        Config::read_from(&self.config_path).map_err(|error| {
            let message = format!(
                "Saving is blocked: {error:#}. Repair or restore the configuration, then use Discard Changes to reload it. Your in-memory edits have been kept."
            );
            self.config_load_error = Some(message.clone());
            error!(error = %message, "Failed to read configuration");
            error.context(message)
        })
    }

    /// Save a profile that was just created, edited or deleted. On failure the profile list and
    /// selection go back to `previous`, so moves from the running daemon still reach the profile
    /// it was started with.
    pub fn commit_profile_change(&mut self, previous: Config, previous_idx: usize) -> Result<()> {
        let Err(error) = self.save_config(SaveMode::Implicit) else {
            return Ok(());
        };
        self.config = previous;
        self.selected_profile_idx = previous_idx;

        // A save can fail after the new file is in place, when its directory cannot be synced.
        let profiles = |config: &Config| {
            let names: Vec<_> = config
                .profiles
                .iter()
                .map(|profile| profile.profile_name.clone())
                .collect();
            (config.global.selected_profile.clone(), names)
        };
        if Config::read_from(&self.config_path)
            .is_ok_and(|disk| profiles(&disk) != profiles(&self.config))
        {
            return Err(error.context(
                "The profiles in the file differ from the ones shown here; use Discard Changes to load the file",
            ));
        }
        Err(error)
    }

    /// Reload the file, dropping unsaved edits and moves. The daemon restarts only if it is
    /// running something other than what the file now describes; one that is still starting
    /// picks up the reloaded configuration when it connects.
    pub fn discard_changes(&mut self) -> Result<()> {
        let config = self.read_config_for_reload()?;
        self.synced_profiles.clone_from(&config.profiles);
        self.dropped_moves.clear();
        self.config = config;
        self.profile_editors_reload_pending = true;
        self.config_load_error = None;

        // Re-find selected profile index after reload
        self.selected_profile_idx = self
            .config
            .profiles
            .iter()
            .position(|p| p.profile_name == self.config.global.selected_profile)
            .unwrap_or(0);

        self.settings_changed = false;
        self.pending_position_save = false;
        self.spatial_dirty_profiles.clear();
        self.discovered_sources.clear();
        self.config_status_message = Some(StatusMessage {
            text: "Changes discarded".to_string(),
            color: COLOR_ERROR,
        });
        info!("Configuration changes discarded");

        if let Some(applied) = &self.applied_config
            && startup_config(&self.config, None).ok().as_ref() != Some(applied)
        {
            info!("The daemon is running discarded settings - restarting it");
            self.replace_daemon();
        }
        Ok(())
    }

    pub fn save_thumbnail_positions(&mut self) -> Result<()> {
        self.persist_config(SaveMode::Positions)
            .context("Failed to save configuration")?;

        self.config_status_message = Some(StatusMessage {
            text: "Thumbnail positions saved".to_string(),
            color: STATUS_RUNNING,
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{SaveMode, SharedState};
    use crate::common::ipc::ConfigMessage;
    use crate::config::profile::{Config, Profile};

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
        state.pending_position_save = true;
        state
            .spatial_dirty_profiles
            .insert(state.config.profiles[0].profile_name.clone());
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
            assert!(state.settings_changed && state.pending_position_save);
            assert_eq!(state.spatial_dirty_profiles.len(), 1);
            assert!(state.config_load_error.is_none());
        }
        assert!(!state.switch_profile(1));
        assert_eq!(state.selected_profile_idx, 0);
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
        assert!(!state.settings_changed && !state.pending_position_save);
        assert!(state.spatial_dirty_profiles.is_empty());
        assert!(
            Config::read_from(&path)
                .unwrap()
                .validate_cycle_group_names()
                .is_ok()
        );
    }

    #[test]
    fn test_shared_state_initialization() {
        // Use default config
        let config = Config::default();
        let state = SharedState::new(config.clone(), false);

        // Verify default health state
        assert!(!state.ipc_healthy);
        assert_eq!(state.missed_heartbeats, 0);
        assert_eq!(state.selected_profile_idx, 0);
        assert!(state.daemon.is_none());
        assert!(!state.settings_changed);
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
        assert_eq!(state.selected_profile_idx, 1);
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

        assert_eq!(state.selected_profile_idx, 0);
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

        assert_eq!(state.selected_profile_idx, 0);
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

        let ConfigMessage::InitialConfig(config) = receiver.recv().unwrap() else {
            panic!("expected startup path to send InitialConfig");
        };
        assert_eq!(config.profile.profile_name, "default");
    }

    #[test]
    fn send_initial_config_to_daemon_requires_command_channel() {
        let mut state = SharedState::new(Config::default(), false);

        let error = state.send_initial_config_to_daemon().unwrap_err();

        assert_eq!(
            error.to_string(),
            "Daemon IPC command channel is unavailable"
        );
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
        state.pending_position_save = true;
        state.spatial_dirty_profiles.insert("Second".into());
        let edited = serde_json::to_value(&state.config).unwrap();
        std::fs::write(&path, b"{broken").unwrap();

        assert!(state.discard_changes().is_err());
        assert_eq!(serde_json::to_value(&state.config).unwrap(), edited);
        assert_eq!(state.selected_profile_idx, 1);
        assert_eq!(state.spatial_dirty_profiles, ["Second".into()].into());
        assert!(state.settings_changed && state.pending_position_save);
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
        assert!(!state.settings_changed && !state.pending_position_save);
        assert!(state.spatial_dirty_profiles.is_empty());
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
                state.pending_position_save = true;
                assert!(state.save_config(mode).is_err());
                assert!(state.config_load_error.is_some());
                assert!(state.settings_changed && state.pending_position_save);
                if missing {
                    assert!(!path.exists());
                } else {
                    assert_eq!(std::fs::read(&path).unwrap(), b"{broken");
                }
            }
        }
    }

    #[test]
    fn test_heartbeat_processing() {
        use crate::common::ipc::DaemonMessage;
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        let config = Config::default();
        let mut state = SharedState::new(config, false);

        // Simulate a state where we haven't heard from daemon in a while
        state.ipc_healthy = false;
        state.missed_heartbeats = 5;
        state.last_heartbeat = Instant::now() - Duration::from_secs(20);

        // Inject a channel to simulate daemon messages
        let (tx, rx) = mpsc::channel();
        state.daemon_status_rx = Some(rx);

        // Send a heartbeat
        tx.send(DaemonMessage::Heartbeat).unwrap();

        // Process messages
        state.poll_daemon();

        // Verify state reset
        assert!(
            state.ipc_healthy,
            "Heartbeat should set ipc_healthy to true"
        );
        assert_eq!(
            state.missed_heartbeats, 0,
            "Heartbeat should reset missed count"
        );
        assert!(
            state.last_heartbeat.elapsed() < Duration::from_secs(1),
            "Heartbeat should update timestamp"
        );
    }

    #[test]
    fn position_merge_preserves_saved_settings_and_source_identities() {
        use crate::common::types::{CharacterSettings, Dimensions};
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
        use crate::common::types::CharacterSettings;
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
        state.selected_profile_idx = 1;
        for profile in &mut state.config.profiles {
            profile
                .character_thumbnails
                .insert("Character".into(), CharacterSettings::new(10, 20, 30, 40));
        }
        state.synced_profiles.clone_from(&state.config.profiles);
        state
            .spatial_dirty_profiles
            .extend(["First".into(), "Second".into()]);
        state.pending_position_save = true;
        state.persist_config(SaveMode::AutoPositions).unwrap();
        let disk = Config::read_from(&path).unwrap();
        assert_eq!(disk.global.selected_profile, "First");
        assert_eq!(state.selected_profile_idx, 1);
        assert_eq!(disk.profiles[0].character_thumbnails["Character"].x, 10);
        assert!(disk.profiles[1].character_thumbnails.is_empty());
        assert!(disk.profiles[2].character_thumbnails.is_empty());
        assert_eq!(state.spatial_dirty_profiles, ["Second".into()].into());
        assert!(!state.pending_position_save);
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
        use crate::common::types::CharacterSettings;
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
                state.config.profiles.push(profile);
            } else {
                state.config.profiles[0]
                    .custom_windows
                    .push(serde_json::from_value(serde_json::json!({"alias": "Unsaved"})).unwrap());
                state.config.profiles[0]
                    .custom_source_thumbnails
                    .insert("Unsaved".into(), CharacterSettings::new(1, 2, 3, 4));
            }
            for profile in &mut state.config.profiles {
                profile
                    .character_thumbnails
                    .insert("Valid".into(), CharacterSettings::new(10, 20, 30, 40));
                state
                    .spatial_dirty_profiles
                    .insert(profile.profile_name.clone());
            }
            state.settings_changed = true;
            state.pending_position_save = true;
            let dirty = state.spatial_dirty_profiles.clone();
            assert!(state.persist_config(mode).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), original);
            assert_eq!(state.spatial_dirty_profiles, dirty);
            assert!(state.settings_changed && state.pending_position_save);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn write_failure_retains_work_for_retry() {
        use crate::common::types::CharacterSettings;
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
            let readonly_path =
                std::path::PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()));
            let mut state = SharedState::at_path(config, &readonly_path);
            state.config.profiles[0]
                .character_thumbnails
                .insert("Character".into(), CharacterSettings::new(10, 20, 30, 40));
            state.synced_profiles.clone_from(&state.config.profiles);
            state
                .spatial_dirty_profiles
                .insert(state.config.global.selected_profile.clone());
            state.pending_position_save = true;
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
            assert!(state.settings_changed && state.pending_position_save);
            assert!(!state.spatial_dirty_profiles.is_empty());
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
            assert!(!state.pending_position_save);
            assert!(state.spatial_dirty_profiles.is_empty());
        }
    }

    // Return disk, edited, and expected implicit-save configurations. The expected value
    // is built directly so the regression does not share the production merge helper.
    fn customization_configs() -> (Config, Config, Config) {
        use crate::common::types::{CharacterSettings, Dimensions, PreviewMode};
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
            let mut state = SharedState::at_path(edited.clone(), &path);
            state.settings_changed = true;
            state
                .spatial_dirty_profiles
                .insert(edited.global.selected_profile.clone());
            state.pending_position_save = true;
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
            assert!(!state.has_unsaved_changes());
            assert!(!state.pending_position_save);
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
        let mut state = SharedState::at_path(edited, &path);
        let (tx, rx) = ipc_channel::ipc::channel().unwrap();
        state.ipc_config_tx = Some(tx);
        for profile in &expected.profiles {
            state.config.global.selected_profile = profile.profile_name.clone();
            let memory = serde_json::to_value(&state.config).unwrap();
            state.send_initial_config_to_daemon().unwrap();
            let ConfigMessage::InitialConfig(snapshot) = rx.recv().unwrap() else {
                panic!("expected initial configuration");
            };
            assert_eq!(
                serde_json::to_value(&snapshot.profile).unwrap(),
                serde_json::to_value(profile).unwrap()
            );
            assert_eq!(snapshot.character_thumbnails, profile.character_thumbnails);
            assert_eq!(
                snapshot.custom_source_thumbnails,
                profile.custom_source_thumbnails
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
        let ConfigMessage::InitialConfig(snapshot) = rx.recv().unwrap() else {
            panic!("expected initial configuration");
        };
        let profile = edited.get_active_profile().unwrap();
        assert_eq!(
            serde_json::to_value(&snapshot.profile).unwrap(),
            serde_json::to_value(profile).unwrap()
        );
        assert_eq!(snapshot.character_thumbnails, profile.character_thumbnails);
        assert_eq!(
            snapshot.custom_source_thumbnails,
            profile.custom_source_thumbnails
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"{broken");
    }
}
