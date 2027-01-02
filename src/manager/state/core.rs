use std::process::Child;
use std::sync::mpsc::Receiver;
use std::time::Instant;

use anyhow::{Context, Result};
use tracing::{debug, error, info, warn};

use crate::common::constants::manager_ui::*;
use crate::common::ipc::{ConfigMessage, DaemonMessage, SessionMemory};
use crate::config::DaemonConfig;
use crate::config::profile::{Config, Profile};
use ipc_channel::ipc::IpcSender;

use super::daemon::PendingLaunch;
use super::layout::ProfileLayout;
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
    /// Save only what moved on the screen, in profiles that save positions automatically.
    AutoPositions,
    /// Save only spatial fields across all profiles, regardless of auto-save settings.
    Positions,
}

/// A change of the profile list. The index is that of the profile it is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileChange {
    Create(ProfileDetails),
    Duplicate(usize, ProfileDetails),
    Edit(usize, ProfileDetails),
    Delete(usize),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProfileDetails {
    pub name: String,
    pub description: String,
}

/// A profile's name in the file and the one it is about to be saved under.
struct Renamed {
    from: String,
    to: String,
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
    /// Consumed before profile editors render after a successful profile replacement.
    pub profile_editors_reload_pending: bool,
    pub should_quit: bool,
    pub last_save_attempt: Instant,
    /// What the running daemon was started with, plus the moves it has reported since.
    /// `None` until a child has received its configuration, and again once it is gone.
    pub(super) applied_config: Option<DaemonConfig>,
    /// Where the previews of each profile are in the file and on the screen.
    pub(super) layouts: Vec<ProfileLayout>,

    /// What the last daemon knew, for the next one.
    pub(super) session_memory: SessionMemory,

    // IPC
    pub ipc_config_tx: Option<IpcSender<ConfigMessage>>,
    pub(super) pending_launch: Option<PendingLaunch>,
    pub daemon_status_rx: Option<Receiver<DaemonMessage>>,

    // IPC health monitoring
    pub ipc_healthy: bool,
    pub last_heartbeat: Instant,
}

fn saves_automatically(config: &Config, layout: &ProfileLayout) -> bool {
    config
        .profile(layout.profile_name())
        .is_some_and(|profile| profile.thumbnail_auto_save_position)
}

fn saved_profile_mut<'a>(disk: &'a mut Config, name: &str) -> Result<&'a mut Profile> {
    disk.profile_mut(name)
        .with_context(|| format!("Cannot save positions: profile '{name}' is not saved"))
}

/// Build what a daemon started now would receive. With automatic position saving off, geometry
/// saved in `disk` replaces unsaved moves, keeping current customizations and identities.
fn startup_config(config: &Config, disk: Option<&Config>) -> Result<DaemonConfig> {
    let mut profile = config
        .get_active_profile()
        .cloned()
        .context("The selected profile no longer exists")?;
    if !profile.thumbnail_auto_save_position
        && let Some(saved) = disk.and_then(|disk| disk.profile(&profile.profile_name))
    {
        debug!("Auto-save disabled: using explicit disk positions for daemon startup");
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
        profile,
        profile_hotkeys,
        runtime_hidden: false,
    })
}

fn change_profile_list(config: &mut Config, change: ProfileChange) {
    let active = config.active_profile_idx();
    let profiles = &mut config.profiles;
    match change {
        ProfileChange::Create(ProfileDetails { name, description }) => {
            profiles.push(Profile::default_with_name(name, description));
        }
        ProfileChange::Duplicate(idx, ProfileDetails { name, description }) => {
            profiles.push(Profile {
                profile_name: name,
                profile_description: description,
                // Switch keys of all profiles are live at once, so the copy needs its own.
                hotkey_profile_switch: None,
                ..profiles[idx].clone()
            });
        }
        ProfileChange::Edit(idx, ProfileDetails { name, description }) => {
            if idx == active {
                config.global.selected_profile = name.clone();
            }
            profiles[idx].profile_name = name;
            profiles[idx].profile_description = description;
        }
        ProfileChange::Delete(idx) => {
            profiles.remove(idx);
            if idx == active {
                let next = &profiles[idx.min(profiles.len() - 1)];
                config.global.selected_profile = next.profile_name.clone();
            }
        }
    }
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
        Self {
            layouts: ProfileLayout::all_saved(&config),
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
            profile_editors_reload_pending: false,
            should_quit: false,
            last_save_attempt: Instant::now(),
            applied_config: None,
            session_memory: SessionMemory::default(),

            ipc_config_tx: None,
            pending_launch: None,
            daemon_status_rx: None,

            ipc_healthy: false,
            last_heartbeat: Instant::now(),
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
        let mut profiles = self.config.profiles.iter();
        let disk = if profiles.any(|profile| !profile.thumbnail_auto_save_position) {
            Config::read_from(&self.config_path).ok()
        } else {
            None
        };
        let daemon_config = startup_config(&self.config, disk.as_ref())?;

        if let Err(e) = tx.send(ConfigMessage::InitialConfig(
            Box::new(daemon_config.clone()),
            self.session_memory.clone(),
        )) {
            error!(error = %e, "Failed to send initial config to daemon");
            return Err(anyhow::anyhow!(
                "Failed to send initial config to daemon: {}",
                e
            ));
        }
        self.applied_config = Some(daemon_config);
        self.session_memory = SessionMemory::default();
        if let Some(disk) = &disk {
            self.forget_manual_moves(disk);
        }

        debug!("Sent initial config to daemon");
        Ok(())
    }

    /// With automatic saving off, a daemon starts with the saved layout, so unsaved moves are off
    /// the screen. Forget them here too, or a later save would bring them back.
    fn forget_manual_moves(&mut self, disk: &Config) {
        for profile in &mut self.config.profiles {
            if profile.thumbnail_auto_save_position {
                continue;
            }
            let name = &profile.profile_name;
            let saved = disk.profile(name);
            let layout = self.layouts.iter_mut().find(|l| l.profile_name() == name);
            if let (Some(saved), Some(layout)) = (saved, layout) {
                layout.follow_file(profile, saved);
            }
        }
    }

    pub fn save_config(&mut self, mode: SaveMode) -> Result<()> {
        self.persist_config(mode)?;
        self.report_saved();
        Ok(())
    }

    fn report_saved(&mut self) {
        self.config_status_message = Some(StatusMessage {
            text: "Configuration saved successfully".to_string(),
            color: COLOR_SUCCESS,
        });
        info!("Configuration saved to disk");
    }

    /// Save on a clean exit. Pending setting edits keep the whole implicit save. Otherwise
    /// only automatic positions, previews first seen since the last save and the window size
    /// are patched into the file as it is now, so an idle Manager never writes back settings
    /// it loaded earlier. Previews already saved keep their saved geometry.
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
        for layout in &self.layouts {
            if let Some(saved) = disk_config.profile_mut(layout.profile_name()) {
                changed |= layout.store_new_previews(saved);
            }
        }
        if changed {
            disk_config.save_to(&self.config_path)?;
        }
        Ok(())
    }

    pub fn has_unsaved_changes(&self) -> bool {
        self.settings_changed || self.layouts.iter().any(ProfileLayout::has_moves)
    }

    pub(super) fn has_automatic_position_changes(&self) -> bool {
        self.layouts
            .iter()
            .any(|layout| layout.has_moves() && saves_automatically(&self.config, layout))
    }

    /// Save what moved on the screen in profiles that save positions automatically. The rest of
    /// the file stays as it is now, and geometry set in the editor waits for an explicit save.
    fn save_moves(&mut self, mut disk: Config) -> Result<()> {
        let automatic = |layout: &ProfileLayout| saves_automatically(&self.config, layout);
        let mut changed = false;
        for layout in &self.layouts {
            if layout.has_moves() && automatic(layout) {
                changed |= layout.store_moves(saved_profile_mut(&mut disk, layout.profile_name())?);
            }
        }
        if changed {
            disk.save_to(&self.config_path)?;
        }
        for layout in &mut self.layouts {
            if automatic(layout) {
                layout.mark_saved();
            }
        }
        Ok(())
    }

    /// Save every position and size as it is in memory, and nothing else.
    fn save_all_positions(&mut self, mut disk: Config) -> Result<()> {
        for profile in &self.config.profiles {
            let saved = saved_profile_mut(&mut disk, &profile.profile_name)?;
            for (source, settings) in profile.thumbnails() {
                if !saved.accepts_thumbnail(&source) {
                    anyhow::bail!(
                        "Cannot save positions: custom source '{}' in profile '{}' is not saved",
                        source.name,
                        profile.profile_name
                    );
                }
                saved.update_thumbnail_spatial(&source, settings.position(), settings.dimensions);
            }
        }
        disk.save_to(&self.config_path)?;
        self.layouts = ProfileLayout::all_saved(&self.config);
        Ok(())
    }

    /// Persist Manager-owned configuration without sending a daemon command.
    /// Runtime application is handled by explicit daemon restart or narrow IPC deltas.
    pub(super) fn persist_config(&mut self, mode: SaveMode) -> Result<()> {
        self.persist_renamed(mode, None)
    }

    /// Like [`Self::persist_config`], for a profile that the file still has under another name.
    fn persist_renamed(&mut self, mode: SaveMode, renamed: Option<Renamed>) -> Result<()> {
        if let Some(error) = &self.config_load_error {
            anyhow::bail!("{error}");
        }
        self.validate_config()?;
        let disk_config = self.read_config_for_reload()?;

        match mode {
            SaveMode::AutoPositions => return self.save_moves(disk_config),
            SaveMode::Positions => return self.save_all_positions(disk_config),
            SaveMode::Explicit | SaveMode::Implicit => {}
        }

        let mut config_to_save = self.config.clone();

        if mode == SaveMode::Implicit {
            for profile in &mut config_to_save.profiles {
                let name = match &renamed {
                    Some(renamed) if renamed.to == profile.profile_name => &renamed.from,
                    _ => &profile.profile_name,
                };
                if !profile.thumbnail_auto_save_position
                    && let Some(disk) = disk_config.profile(name)
                    && let Some(layout) = self.layouts.iter().find(|l| l.profile_name() == name)
                {
                    layout.undo_moves(profile, disk);
                }
            }
        }

        // Write current state to disk. The Manager applies settings by restarting the daemon.
        config_to_save.save_to(&self.config_path)?;
        // Moves left out of the file are still unsaved.
        self.layouts = std::iter::zip(config_to_save.profiles, self.config.profiles.clone())
            .map(|(saved, reported)| ProfileLayout::new(saved, reported))
            .collect();

        self.settings_changed = false;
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
        debug!(profile_idx = idx, %profile_name, "Profile switch requested");

        let previous_profile_name = self.config.global.selected_profile.clone();
        self.config.global.selected_profile = profile_name;

        // Save config with new selection
        if let Err(err) = self.save_config(SaveMode::Implicit) {
            error!(error = ?err, "Failed to save config after profile switch");
            self.config.global.selected_profile = previous_profile_name;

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
            info!(
                "Switched to the profile {}",
                self.config.global.selected_profile
            );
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

    /// Change the profile list, save it and restart the daemon. Returns whether that worked; if
    /// not, the list is as it was.
    pub fn change_profiles(&mut self, change: ProfileChange) -> bool {
        let previous = self.config.clone();
        let deletes = matches!(change, ProfileChange::Delete(_));
        let renamed = match &change {
            ProfileChange::Edit(idx, details) => Some(Renamed {
                from: previous.profiles[*idx].profile_name.clone(),
                to: details.name.clone(),
            }),
            _ => None,
        };
        change_profile_list(&mut self.config, change);
        if let Err(err) = self.persist_renamed(SaveMode::Implicit, renamed) {
            error!(error = ?err, "Failed to save config after a profile change");
            // Moves from the running daemon must still reach the profile it was started with.
            self.config = previous;
            self.status_message = Some(StatusMessage {
                text: format!("Save failed: {err:#}"),
                color: COLOR_ERROR,
            });
            return false;
        }
        self.report_saved();
        self.profile_editors_reload_pending |= deletes;
        self.reload_daemon_config();
        true
    }

    /// Reload the file, dropping unsaved edits and moves. The daemon restarts only if it is
    /// running something other than what the file now describes; one that is still starting
    /// picks up the reloaded configuration when it connects.
    pub fn discard_changes(&mut self) -> Result<()> {
        let config = self.read_config_for_reload()?;
        self.layouts = ProfileLayout::all_saved(&config);
        self.config = config;
        self.profile_editors_reload_pending = true;
        self.config_load_error = None;

        self.settings_changed = false;
        self.config_status_message = Some(StatusMessage {
            text: "Changes discarded".to_string(),
            color: COLOR_ERROR,
        });
        info!("Configuration changes discarded");

        if let Some(applied) = &self.applied_config
            && startup_config(&self.config, None).ok().as_ref() != Some(applied)
        {
            info!("Restarting the previews, which still use the discarded settings");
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
mod tests;
