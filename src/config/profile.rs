//! Profile-based configuration for the Manager
//!
//! Supports multiple profiles, each containing visual settings (opacity, border, text),
//! hotkey bindings, and per-source thumbnail positions.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use tracing::{debug, info, warn};

use crate::common::types::{CharacterSettings, Dimensions, Position, SourceIdentity};

/// A named group of typed sources for cycling.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CycleGroup {
    pub name: String,
    // Older versions wrote "characters" and "slots".
    #[serde(default, alias = "characters", alias = "slots")]
    pub cycle_list: Vec<CycleSlot>,
    pub hotkey_forward: Option<crate::config::HotkeyBinding>,
    pub hotkey_backward: Option<crate::config::HotkeyBinding>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum CycleSlot {
    #[serde(rename = "eve")]
    Eve(String),
    #[serde(rename = "source")]
    Source(String),
}

impl CycleGroup {
    pub fn default_group() -> Self {
        Self {
            name: "Default".to_string(),
            cycle_list: Vec::new(),
            hotkey_forward: None,
            hotkey_backward: None,
        }
    }
}

/// Rule for identifying and naming arbitrary application windows
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomWindowRule {
    /// Pattern to match window title (optional)
    pub title_pattern: Option<String>,
    /// Pattern to match window class/process (optional)
    pub class_pattern: Option<String>,
    /// Display name used as the custom-source identity key.
    pub alias: String,

    // --- Layout Overrides ---
    /// Default width for this source type
    #[serde(default = "default_thumbnail_width")]
    pub default_width: u16,
    /// Default height for this source type
    #[serde(default = "default_thumbnail_height")]
    pub default_height: u16,
    /// If true, only preview the first matching window found
    #[serde(default)]
    pub limit: bool,

    // --- Visual Overrides (Optional) ---
    // Border Overrides
    pub active_border_color: Option<String>,
    pub inactive_border_color: Option<String>,
    pub active_border_size: Option<u16>,
    pub inactive_border_size: Option<u16>,

    // Text Overrides
    pub text_color: Option<String>,
    pub text_size: Option<u16>,
    pub text_x: Option<i16>,
    pub text_y: Option<i16>,

    // Behavior Overrides
    #[serde(default)]
    pub preview_mode: Option<crate::common::types::PreviewMode>,
    /// If true, this source is exempt from minimize-on-switch behavior
    #[serde(default)]
    pub exempt_from_minimize: bool,
    /// Per-source override for preview rendering.
    /// None = use global setting, Some(true) = always show, Some(false) = always hide
    #[serde(default)]
    pub override_render_preview: Option<bool>,
    /// Specific hotkey to activate this source directly
    pub hotkey: Option<crate::config::HotkeyBinding>,
}

impl CustomWindowRule {
    /// Whether a window with this title and class matches the rule.
    ///
    /// Every pattern the rule defines must occur in its field, ignoring case, and a rule
    /// with no pattern matches nothing. Both preview backends use this.
    pub fn matches(&self, title: &str, class: &str) -> bool {
        let contains =
            |field: &str, pattern: &str| field.to_lowercase().contains(&pattern.to_lowercase());
        if self.title_pattern.is_none() && self.class_pattern.is_none() {
            return false;
        }
        self.title_pattern
            .as_deref()
            .is_none_or(|pattern| contains(title, pattern))
            && self
                .class_pattern
                .as_deref()
                .is_none_or(|pattern| contains(class, pattern))
    }
}

/// Hotkey backend type selection
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HotkeyBackendType {
    /// X11 XGrabKey backend (default, secure, no permissions required)
    X11,
    /// evdev raw input backend (optional, requires input group membership)
    Evdev,
}

/// Group participation for unidentified clients; dedicated hotkeys work in either mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoggedOutUnidentifiedCycleMode {
    /// Use only dedicated hotkeys for unidentified logged-out clients.
    SeparateHotkeys,
    /// Append unidentified logged-out clients after configured cycle group entries.
    AppendToGroups,
}

/// A click on a preview with Ctrl, Alt or both held, for an action other than switching to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreviewClick {
    CtrlLeft,
    AltLeft,
    CtrlAltLeft,
    CtrlRight,
    AltRight,
    CtrlAltRight,
}

impl PreviewClick {
    pub const ALL: [Self; 6] = [
        Self::CtrlLeft,
        Self::AltLeft,
        Self::CtrlAltLeft,
        Self::CtrlRight,
        Self::AltRight,
        Self::CtrlAltRight,
    ];

    pub fn display_name(self) -> &'static str {
        match self {
            Self::CtrlLeft => "Ctrl + left-click",
            Self::AltLeft => "Alt + left-click",
            Self::CtrlAltLeft => "Ctrl + Alt + left-click",
            Self::CtrlRight => "Ctrl + right-click",
            Self::AltRight => "Alt + right-click",
            Self::CtrlAltRight => "Ctrl + Alt + right-click",
        }
    }
}

/// Top-level configuration with profile support
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub global: GlobalSettings,
    #[serde(
        default = "default_profiles",
        deserialize_with = "crate::config::migration::deserialize_profiles"
    )]
    pub profiles: Vec<Profile>,
}

/// When the Manager window hides in the system tray instead of being minimized or closed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HideInTray {
    #[default]
    Never,
    WhenClosed,
    WhenMinimized,
    WhenMinimizedOrClosed,
}

impl HideInTray {
    pub fn when_minimized(self) -> bool {
        matches!(self, Self::WhenMinimized | Self::WhenMinimizedOrClosed)
    }

    pub fn when_closed(self) -> bool {
        matches!(self, Self::WhenClosed | Self::WhenMinimizedOrClosed)
    }
}

/// Reads the setting from files of version 1.10 and older too, which had "minimize_to_tray".
mod hide_in_tray {
    use super::HideInTray;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize, Deserialize)]
    struct Setting {
        hide_in_tray: Option<HideInTray>,
        #[serde(default, skip_serializing)]
        minimize_to_tray: bool,
    }

    pub fn serialize<S: Serializer>(value: &HideInTray, to: S) -> Result<S::Ok, S::Error> {
        let setting = Setting {
            hide_in_tray: Some(*value),
            minimize_to_tray: false,
        };
        setting.serialize(to)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(from: D) -> Result<HideInTray, D::Error> {
        let setting = Setting::deserialize(from)?;
        Ok(match (setting.hide_in_tray, setting.minimize_to_tray) {
            (Some(value), _) => value,
            (None, true) => HideInTray::WhenMinimized,
            (None, false) => HideInTray::Never,
        })
    }
}

/// Global application settings (applies to all profiles)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GlobalSettings {
    #[serde(default = "default_profile_name")]
    pub selected_profile: String,
    #[serde(default = "default_window_width")]
    pub window_width: u16,
    #[serde(default = "default_window_height")]
    pub window_height: u16,
    #[serde(default = "default_backup_enabled")]
    pub backup_enabled: bool,
    #[serde(default = "default_backup_interval_days")]
    pub backup_interval_days: u32,
    #[serde(default = "default_backup_retention_count")]
    pub backup_retention_count: u32,
    #[serde(flatten, with = "hide_in_tray")]
    pub hide_in_tray: HideInTray,
    #[serde(default)]
    pub start_minimized_to_tray: bool,
}

/// Profile - A complete set of visual and behavioral settings
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    #[serde(default = "default_profile_name")]
    pub profile_name: String,
    #[serde(default)]
    pub profile_description: String,

    // Thumbnail default dimensions
    /// Default thumbnail width for new characters
    #[serde(default = "default_thumbnail_width")]
    pub thumbnail_default_width: u16,
    /// Default thumbnail height for new characters
    #[serde(default = "default_thumbnail_height")]
    pub thumbnail_default_height: u16,
    /// Whether new previews with no saved coordinates should use a fixed top-left screen position
    #[serde(default)]
    pub thumbnail_default_position_enabled: bool,
    /// Stored fixed top-left screen position for new previews with no saved coordinates
    #[serde(default)]
    pub thumbnail_default_position: Position,

    // Thumbnail visual settings
    /// Enable/disable thumbnail rendering entirely (daemon still runs for hotkeys)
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
    #[serde(default = "default_border_size")]
    pub thumbnail_inactive_border_size: u16,
    #[serde(default = "default_inactive_border_color")]
    pub thumbnail_inactive_border_color: String,
    pub thumbnail_text_size: u16,
    pub thumbnail_text_x: i16,
    pub thumbnail_text_y: i16,
    #[serde(default = "default_text_font_family")]
    pub thumbnail_text_font: String,
    pub thumbnail_text_color: String,

    // Thumbnail behavior settings
    /// Automatically save thumbnail positions when dragged
    /// If disabled, positions can be manually saved via system tray menu
    #[serde(default = "default_auto_save_thumbnail_positions")]
    pub thumbnail_auto_save_position: bool,
    #[serde(default = "default_snap_threshold")]
    pub thumbnail_snap_threshold: u16,
    #[serde(default)]
    pub thumbnail_hide_not_focused: bool,
    /// Hide the sole tracked EVE client preview.
    #[serde(default)]
    pub thumbnail_hide_when_single_client: bool,
    /// Hide the confirmed active EVE or custom-source preview.
    #[serde(default)]
    pub thumbnail_hide_active: bool,
    /// When a new character logs in without saved coordinates, inherit the previous character's thumbnail position
    /// This keeps thumbnails in place when swapping characters on the same EVE client
    #[serde(default = "default_preserve_thumbnail_position_on_swap")]
    pub thumbnail_preserve_position_on_swap: bool,
    /// When an EVE client logs out, keep showing the last known character name in its thumbnail label
    #[serde(default = "default_show_logged_out_character_name")]
    pub thumbnail_show_logged_out_character_name: bool,

    // Client behavior settings
    #[serde(default)]
    pub client_minimize_on_switch: bool,
    /// When minimized, show "MINIMIZED" text overlay
    #[serde(default)]
    pub client_minimize_show_overlay: bool,

    // Hotkey settings (per-profile)
    /// Hotkey backend selection (X11 or evdev)
    #[serde(default = "default_hotkey_backend")]
    pub hotkey_backend: HotkeyBackendType,

    /// Selected input device for hotkey monitoring (by-id name, None = all devices)
    /// Only used by evdev backend
    #[serde(default)]
    pub hotkey_input_device: Option<String>,

    // REMOVED LEGACY FIELDS in favor of cycle_groups
    // hotkey_cycle_forward, hotkey_cycle_backward, hotkey_cycle_group are now inside CycleGroup
    /// Multiple cycle groups, each with its own source list and hotkeys.
    #[serde(default)]
    pub cycle_groups: Vec<CycleGroup>,

    /// Include logged-out characters in hotkey cycle if they were previously logged in during this session
    #[serde(default)]
    pub hotkey_logged_out_cycle: bool,
    /// Whether unidentified clients also participate in normal cycle groups
    #[serde(default = "default_logged_out_unidentified_cycle_mode")]
    pub hotkey_logged_out_unidentified_cycle_mode: LoggedOutUnidentifiedCycleMode,
    /// Dedicated forward hotkey for unidentified logged-out clients
    #[serde(default)]
    pub hotkey_logged_out_unidentified_cycle_forward: Option<crate::config::HotkeyBinding>,
    /// Dedicated backward hotkey for unidentified logged-out clients
    #[serde(default)]
    pub hotkey_logged_out_unidentified_cycle_backward: Option<crate::config::HotkeyBinding>,

    /// Require a tracked source window to be focused for hotkeys to work.
    #[serde(default)]
    pub hotkey_require_eve_focus: bool,

    /// Reset cycle index to the beginning when switching between cycle groups
    #[serde(default)]
    pub hotkey_cycle_reset_index: bool,

    /// Hotkey to switch to this profile (global)
    #[serde(default)]
    pub hotkey_profile_switch: Option<crate::config::HotkeyBinding>,

    /// Hotkey to temporarily skip the current source in the cycle.
    #[serde(default)]
    pub hotkey_toggle_skip: Option<crate::config::HotkeyBinding>,

    /// Click on a preview that does the same for the source it shows.
    #[serde(default)]
    pub click_toggle_skip: Option<PreviewClick>,

    /// Hotkey to toggle visibility of all thumbnails (ephemeral)
    #[serde(default)]
    pub hotkey_toggle_previews: Option<crate::config::HotkeyBinding>,

    /// EVE character hotkey assignments (character_name -> binding).
    /// Custom source hotkeys live on their CustomWindowRule entries.
    #[serde(default)]
    pub character_hotkeys: HashMap<String, crate::config::HotkeyBinding>,

    // Per-profile character positions and dimensions
    #[serde(default)]
    pub character_thumbnails: HashMap<String, CharacterSettings>,

    /// Per-profile custom source positions and dimensions (separate from characters)
    #[serde(default)]
    pub custom_source_thumbnails: HashMap<String, CharacterSettings>,

    /// Custom window matching rules for external applications
    #[serde(default)]
    pub custom_windows: Vec<CustomWindowRule>,
}

// Default value functions
pub(crate) fn default_border_size() -> u16 {
    crate::common::constants::defaults::border::SIZE
}

pub(crate) fn default_profile_name() -> String {
    crate::common::constants::defaults::behavior::PROFILE_NAME.to_string()
}

pub(crate) fn default_hotkey_backend() -> HotkeyBackendType {
    HotkeyBackendType::X11
}

pub(crate) fn default_logged_out_unidentified_cycle_mode() -> LoggedOutUnidentifiedCycleMode {
    LoggedOutUnidentifiedCycleMode::SeparateHotkeys
}

pub(crate) fn default_backup_enabled() -> bool {
    crate::common::constants::config::backup::ENABLED
}

pub(crate) fn default_backup_interval_days() -> u32 {
    crate::common::constants::config::backup::INTERVAL_DAYS
}

pub(crate) fn default_backup_retention_count() -> u32 {
    crate::common::constants::config::backup::RETENTION_COUNT
}

pub(crate) fn default_window_width() -> u16 {
    crate::common::constants::defaults::manager::WINDOW_WIDTH
}

pub(crate) fn default_window_height() -> u16 {
    crate::common::constants::defaults::manager::WINDOW_HEIGHT
}

pub(crate) fn default_snap_threshold() -> u16 {
    crate::common::constants::defaults::behavior::SNAP_THRESHOLD
}

pub(crate) fn default_preserve_thumbnail_position_on_swap() -> bool {
    crate::common::constants::defaults::behavior::PRESERVE_POSITION_ON_SWAP
}

pub(crate) fn default_show_logged_out_character_name() -> bool {
    false
}

pub(crate) fn default_thumbnail_width() -> u16 {
    crate::common::constants::defaults::thumbnail::WIDTH
}

pub(crate) fn default_thumbnail_height() -> u16 {
    crate::common::constants::defaults::thumbnail::HEIGHT
}

pub(crate) fn default_thumbnail_enabled() -> bool {
    true // Default: thumbnails enabled
}

pub(crate) fn default_border_enabled() -> bool {
    crate::common::constants::defaults::border::ENABLED
}

pub(crate) fn default_inactive_border_enabled() -> bool {
    false // Default: inactive borders disabled
}

pub(crate) fn default_inactive_border_color() -> String {
    crate::common::constants::defaults::border::INACTIVE_COLOR.to_string()
}

pub(crate) fn default_text_font_family() -> String {
    // Try to detect best default TrueType font, but don't fail config creation
    match crate::daemon::select_best_default_font() {
        Ok((name, _path)) => {
            tracing::debug!(font = %name, "Using detected default font for new config");
            name
        }
        Err(_e) => {
            // Empty string = daemon will use from_system_font() which has X11 fallback
            tracing::warn!("Could not detect TrueType font, config will use X11 fallback");
            String::new()
        }
    }
}

pub(crate) fn default_auto_save_thumbnail_positions() -> bool {
    true
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            profile_name: crate::common::constants::defaults::behavior::PROFILE_NAME.to_string(),
            profile_description: crate::common::constants::defaults::behavior::PROFILE_DESCRIPTION
                .to_string(),
            thumbnail_default_width: default_thumbnail_width(),
            thumbnail_default_height: default_thumbnail_height(),
            thumbnail_default_position_enabled: false,
            thumbnail_default_position: Position::default(),
            thumbnail_enabled: default_thumbnail_enabled(),
            thumbnail_opacity: crate::common::constants::defaults::thumbnail::OPACITY_PERCENT,
            thumbnail_active_border: crate::common::constants::defaults::border::ENABLED,
            thumbnail_active_border_size: crate::common::constants::defaults::border::SIZE,
            thumbnail_active_border_color: crate::common::constants::defaults::border::ACTIVE_COLOR
                .to_string(),
            thumbnail_inactive_border: default_inactive_border_enabled(),
            thumbnail_inactive_border_size: crate::common::constants::defaults::border::SIZE,
            thumbnail_inactive_border_color: default_inactive_border_color(),
            thumbnail_text_size: crate::common::constants::defaults::text::SIZE,
            thumbnail_text_x: crate::common::constants::defaults::text::OFFSET_X,
            thumbnail_text_y: crate::common::constants::defaults::text::OFFSET_Y,
            thumbnail_text_font: default_text_font_family(),
            thumbnail_text_color: crate::common::constants::defaults::text::COLOR.to_string(),
            thumbnail_auto_save_position: default_auto_save_thumbnail_positions(),
            thumbnail_snap_threshold: default_snap_threshold(),
            thumbnail_hide_not_focused:
                crate::common::constants::defaults::behavior::HIDE_WHEN_NO_FOCUS,
            thumbnail_hide_when_single_client: false,
            thumbnail_hide_active: false,
            thumbnail_preserve_position_on_swap: default_preserve_thumbnail_position_on_swap(),
            thumbnail_show_logged_out_character_name: default_show_logged_out_character_name(),
            client_minimize_on_switch:
                crate::common::constants::defaults::behavior::MINIMIZE_CLIENTS_ON_SWITCH,
            client_minimize_show_overlay: false, // Default: off (clean minimized look)
            hotkey_backend: default_hotkey_backend(), // Default: X11 (secure, no permissions)
            hotkey_input_device: None, // Default: no device selected (only used by evdev backend)
            hotkey_logged_out_cycle: false, // Default: off
            hotkey_logged_out_unidentified_cycle_mode: default_logged_out_unidentified_cycle_mode(),
            hotkey_logged_out_unidentified_cycle_forward: None,
            hotkey_logged_out_unidentified_cycle_backward: None,
            hotkey_require_eve_focus:
                crate::common::constants::defaults::behavior::HOTKEY_REQUIRE_EVE_FOCUS,
            hotkey_cycle_reset_index: false,
            hotkey_profile_switch: None,
            hotkey_toggle_skip: None,     // User must configure
            click_toggle_skip: None,      // User must configure
            hotkey_toggle_previews: None, // User must configure
            cycle_groups: vec![CycleGroup::default_group()],
            character_hotkeys: HashMap::new(),
            character_thumbnails: HashMap::new(),
            custom_source_thumbnails: HashMap::new(),
            custom_windows: Vec::new(),
        }
    }
}

fn default_profiles() -> Vec<Profile> {
    vec![Profile::default()]
}

impl Default for GlobalSettings {
    fn default() -> Self {
        Self {
            selected_profile: default_profile_name(),
            window_width: default_window_width(),
            window_height: default_window_height(),
            backup_enabled: default_backup_enabled(),
            backup_interval_days: default_backup_interval_days(),
            backup_retention_count: default_backup_retention_count(),
            hide_in_tray: HideInTray::default(),
            start_minimized_to_tray: false,
        }
    }
}

impl Profile {
    /// Create a new profile with default values and the given name
    pub fn default_with_name(name: String, description: String) -> Self {
        Self {
            profile_name: name,
            profile_description: description,
            ..Self::default()
        }
    }

    /// Restore saved geometry for matching identities, retaining current settings and map keys.
    /// New identities without saved geometry keep their current position and dimensions.
    pub(crate) fn restore_saved_thumbnail_spatial(&mut self, saved: &Self) {
        for (current, saved) in [
            (&mut self.character_thumbnails, &saved.character_thumbnails),
            (
                &mut self.custom_source_thumbnails,
                &saved.custom_source_thumbnails,
            ),
        ] {
            for (name, settings) in current {
                if let Some(saved) = saved.get(name) {
                    settings.x = saved.x;
                    settings.y = saved.y;
                    settings.dimensions = saved.dimensions;
                }
            }
        }
    }

    /// Go back to the geometry in `saved`, except for positions and sizes that differ from
    /// `reported`: those were set in the editor. The two are judged separately, because one
    /// preview can be moved on screen and resized in the editor.
    pub(crate) fn restore_unedited_thumbnail_spatial(&mut self, saved: &Self, reported: &Self) {
        for (current, saved, reported) in [
            (
                &mut self.character_thumbnails,
                &saved.character_thumbnails,
                &reported.character_thumbnails,
            ),
            (
                &mut self.custom_source_thumbnails,
                &saved.custom_source_thumbnails,
                &reported.custom_source_thumbnails,
            ),
        ] {
            for (name, settings) in current {
                let (Some(saved), Some(reported)) = (saved.get(name), reported.get(name)) else {
                    continue;
                };
                if settings.position() == reported.position() {
                    (settings.x, settings.y) = (saved.x, saved.y);
                }
                if settings.dimensions == reported.dimensions {
                    settings.dimensions = saved.dimensions;
                }
            }
        }
    }

    /// The settings of every preview, pilots and custom sources alike.
    pub(crate) fn thumbnails(&self) -> impl Iterator<Item = (SourceIdentity, &CharacterSettings)> {
        let pilots = self.character_thumbnails.iter();
        let custom = self.custom_source_thumbnails.iter();
        pilots
            .map(|(name, settings)| (SourceIdentity::eve(name), settings))
            .chain(custom.map(|(name, settings)| (SourceIdentity::custom(name), settings)))
    }

    /// Whether a preview of `source` can be saved here. A custom source belongs to a rule.
    pub(crate) fn accepts_thumbnail(&self, source: &SourceIdentity) -> bool {
        !source.kind.is_custom()
            || self.custom_source_thumbnails.contains_key(&source.name)
            || self
                .custom_windows
                .iter()
                .any(|rule| rule.alias == source.name)
    }

    pub(crate) fn thumbnail_settings(&self, source: &SourceIdentity) -> Option<&CharacterSettings> {
        let map = if source.kind.is_custom() {
            &self.custom_source_thumbnails
        } else {
            &self.character_thumbnails
        };
        map.get(&source.name)
    }

    /// Take over the geometry the daemon reports for a preview that it had as `shown` before.
    /// Reports always carry both position and size, so one that the daemon didn't change leaves
    /// an unsaved edit of it alone. Returns true if anything changed here.
    pub(crate) fn take_reported_thumbnail_spatial(
        &mut self,
        source: &SourceIdentity,
        shown: Option<&CharacterSettings>,
        mut position: Position,
        mut dimensions: Dimensions,
    ) -> bool {
        if let Some(current) = self.thumbnail_settings(source) {
            if shown.is_some_and(|shown| shown.position() == position) {
                position = current.position();
            }
            let kept = match shown.map(|shown| shown.dimensions) {
                Some(size) if !size.is_automatic() => size == dimensions,
                // The daemon filled in an automatic size, which isn't a resize.
                _ => !current.dimensions.is_automatic(),
            };
            if kept {
                dimensions = current.dimensions;
            }
        }
        self.update_thumbnail_spatial(source, position, dimensions)
    }

    /// Update thumbnail position/dimensions if changed.
    /// Returns true if the configuration was modified, false otherwise.
    pub fn update_thumbnail_spatial(
        &mut self,
        source: &SourceIdentity,
        position: Position,
        dimensions: Dimensions,
    ) -> bool {
        let map = if source.kind.is_custom() {
            &mut self.custom_source_thumbnails
        } else {
            &mut self.character_thumbnails
        };

        if let Some(existing) = map.get_mut(&source.name) {
            // Check if anything actually changed
            if existing.x == position.x
                && existing.y == position.y
                && existing.dimensions == dimensions
            {
                // No change
                return false;
            }

            // Update existing entry
            existing.x = position.x;
            existing.y = position.y;
            existing.dimensions = dimensions;
            true
        } else {
            // New entry - always a change
            map.insert(
                source.name.clone(),
                CharacterSettings::new(position.x, position.y, dimensions.width, dimensions.height),
            );
            true
        }
    }

    /// Validate saved names without normalizing or repairing the configuration.
    pub fn validate_cycle_group_names(&self) -> std::result::Result<(), String> {
        let mut seen = std::collections::HashSet::new();
        for group in &self.cycle_groups {
            let name = group.name.trim();
            let reason = if name.is_empty() {
                Some("cannot be empty")
            } else if name != group.name {
                Some("has leading or trailing whitespace")
            } else if !seen.insert(name.to_lowercase()) {
                Some("duplicates another cycle group name")
            } else {
                None
            };
            if let Some(reason) = reason {
                return Err(format!(
                    "Profile '{}': cycle group name '{}' {}",
                    self.profile_name, group.name, reason
                ));
            }
        }
        Ok(())
    }

    /// Commit a trimmed, nonblank name only when no other group uses it.
    pub fn rename_cycle_group(
        &mut self,
        index: usize,
        candidate: &str,
    ) -> std::result::Result<bool, String> {
        let Some(group) = self.cycle_groups.get(index) else {
            return Err("Cycle group no longer exists".to_string());
        };
        let name = candidate.trim();
        if name.is_empty() {
            return Err(format!(
                "Profile '{}': cycle group name cannot be empty",
                self.profile_name
            ));
        }
        let normalized = name.to_lowercase();
        if self
            .cycle_groups
            .iter()
            .enumerate()
            .any(|(other, group)| other != index && group.name.trim().to_lowercase() == normalized)
        {
            return Err(format!(
                "Profile '{}': another cycle group already uses '{}'",
                self.profile_name, name
            ));
        }
        if group.name == name {
            return Ok(false);
        }
        self.cycle_groups[index].name = name.to_string();
        Ok(true)
    }

    /// Generate a display name using the same collision policy as renaming.
    pub fn unused_cycle_group_name(&self, base: &str) -> String {
        let base = base.trim();
        let base = if base.is_empty() { "New Group" } else { base };
        let used: std::collections::HashSet<_> = self
            .cycle_groups
            .iter()
            .map(|group| group.name.trim().to_lowercase())
            .collect();
        let mut name = base.to_string();
        let mut suffix = 2;
        while used.contains(&name.to_lowercase()) {
            name = format!("{base} {suffix}");
            suffix += 1;
        }
        name
    }

    pub fn validate_custom_source_aliases(&self) -> std::result::Result<(), String> {
        let mut seen: HashMap<String, String> = HashMap::new();

        for rule in &self.custom_windows {
            let trimmed = rule.alias.trim();
            if trimmed.is_empty() {
                return Err("Custom source display names cannot be empty".to_string());
            }

            let normalized = trimmed.to_lowercase();
            if let Some(existing) = seen.get(&normalized) {
                return Err(format!(
                    "Duplicate custom source display name '{}'",
                    existing
                ));
            }
            seen.insert(normalized, trimmed.to_string());
        }

        Ok(())
    }

    pub fn validate_custom_source_alias_for_rule(
        &self,
        rule_idx: usize,
        alias: &str,
    ) -> std::result::Result<String, String> {
        let trimmed = alias.trim();
        if trimmed.is_empty() {
            return Err("Custom source display name cannot be empty".to_string());
        }

        let normalized = trimmed.to_lowercase();
        if self
            .custom_windows
            .iter()
            .enumerate()
            .any(|(idx, rule)| idx != rule_idx && rule.alias.trim().to_lowercase() == normalized)
        {
            return Err(format!("Another custom source already uses '{}'", trimmed));
        }

        Ok(trimmed.to_string())
    }

    pub fn rename_custom_source_alias(
        &mut self,
        rule_idx: usize,
        new_alias: &str,
    ) -> std::result::Result<bool, String> {
        let new_alias = self.validate_custom_source_alias_for_rule(rule_idx, new_alias)?;
        let Some(rule) = self.custom_windows.get(rule_idx) else {
            return Err("Custom source rule no longer exists".to_string());
        };

        let old_alias = rule.alias.clone();
        if old_alias == new_alias {
            return Ok(false);
        }

        let old_alias_normalized = old_alias.trim().to_lowercase();
        let old_alias_count = self
            .custom_windows
            .iter()
            .filter(|rule| rule.alias.trim().to_lowercase() == old_alias_normalized)
            .count();

        self.custom_windows[rule_idx].alias = new_alias.clone();

        let old_settings_key = self
            .custom_source_thumbnails
            .keys()
            .find(|key| key.trim().to_lowercase() == old_alias_normalized)
            .cloned();

        if let Some(settings_key) = old_settings_key
            && let Some(settings) = self.custom_source_thumbnails.get(&settings_key).cloned()
        {
            if old_alias_count > 1 {
                self.custom_source_thumbnails
                    .entry(new_alias.clone())
                    .or_insert(settings);
            } else if let Some(settings) = self.custom_source_thumbnails.remove(&settings_key) {
                self.custom_source_thumbnails
                    .insert(new_alias.clone(), settings);
            }
        }

        if old_alias_count == 1 {
            for group in &mut self.cycle_groups {
                for slot in &mut group.cycle_list {
                    if let CycleSlot::Source(name) = slot
                        && name.trim().to_lowercase() == old_alias_normalized
                    {
                        *name = new_alias.clone();
                    }
                }
            }
        }

        Ok(true)
    }

    /// Forget a pilot's settings, hotkey and cycle slots. A custom source with the same name
    /// is a different source and keeps its slots.
    pub fn remove_character(&mut self, name: &str) {
        self.character_thumbnails.remove(name);
        self.character_hotkeys.remove(name);
        for group in &mut self.cycle_groups {
            group
                .cycle_list
                .retain(|slot| !matches!(slot, CycleSlot::Eve(pilot) if pilot == name));
        }
    }

    pub fn remove_custom_source_rule(&mut self, rule_idx: usize) -> bool {
        if rule_idx >= self.custom_windows.len() {
            return false;
        }

        let alias = self.custom_windows.remove(rule_idx).alias;
        let normalized = alias.trim().to_lowercase();
        if !self
            .custom_windows
            .iter()
            .any(|rule| rule.alias.trim().to_lowercase() == normalized)
        {
            if let Some(settings_key) = self
                .custom_source_thumbnails
                .keys()
                .find(|key| key.trim().to_lowercase() == normalized)
                .cloned()
            {
                self.custom_source_thumbnails.remove(&settings_key);
            }
            for group in &mut self.cycle_groups {
                group.cycle_list.retain(|slot| match slot {
                    CycleSlot::Eve(_) => true,
                    CycleSlot::Source(name) => name.trim().to_lowercase() != normalized,
                });
            }
        }

        true
    }
}

impl Config {
    pub fn validate_profile_name(
        &self,
        excluded_idx: Option<usize>,
        candidate: &str,
    ) -> std::result::Result<String, String> {
        let trimmed = candidate.trim();
        if trimmed.is_empty() {
            return Err("Profile name cannot be empty".to_string());
        }

        let normalized = trimmed.to_lowercase();
        if self.profiles.iter().enumerate().any(|(idx, profile)| {
            Some(idx) != excluded_idx && profile.profile_name.trim().to_lowercase() == normalized
        }) {
            return Err(format!("Another profile already uses '{}'", trimmed));
        }

        Ok(trimmed.to_string())
    }

    /// Check that the Manager and daemon can agree on one existing profile. Names that are
    /// merely invalid pass, because the editors can repair those in place.
    pub fn validate_structure(&self) -> Result<()> {
        self.get_active_profile().map(|_| ()).with_context(|| {
            let selected = &self.global.selected_profile;
            format!("The selected profile '{selected}' does not exist")
        })
    }

    pub fn validate_profile_names(&self) -> std::result::Result<(), String> {
        let mut seen: HashMap<String, String> = HashMap::new();

        for profile in &self.profiles {
            let trimmed = profile.profile_name.trim();
            if trimmed.is_empty() {
                return Err("Profile name cannot be empty".to_string());
            }
            if profile.profile_name != trimmed {
                return Err(format!(
                    "Profile name '{}' has leading or trailing whitespace",
                    trimmed
                ));
            }

            let normalized = trimmed.to_lowercase();
            if let Some(existing) = seen.get(&normalized) {
                return Err(format!("Duplicate profile name '{}'", existing));
            }
            seen.insert(normalized, trimmed.to_string());
        }

        Ok(())
    }

    pub fn validate_cycle_group_names(&self) -> std::result::Result<(), String> {
        for profile in &self.profiles {
            profile.validate_cycle_group_names()?;
        }
        Ok(())
    }

    pub fn path() -> PathBuf {
        // Allow overriding config directory via env var (for testing isolation)
        if let Ok(dir) = std::env::var("EVE_PREVIEW_MANAGER_CONFIG_DIR") {
            let mut path = PathBuf::from(dir);
            path.push(crate::common::constants::config::FILENAME);
            return path;
        }

        #[cfg(not(test))]
        let mut path = dirs::config_dir().unwrap_or_else(|| PathBuf::from("."));
        #[cfg(test)]
        let mut path = std::env::temp_dir().join("eve-preview-manager-test");

        path.push(crate::common::constants::config::APP_DIR);
        path.push(crate::common::constants::config::FILENAME);
        path
    }

    /// Load configuration from JSON file or create default
    pub fn load() -> Result<Self> {
        Self::load_from(&Self::path())
    }

    /// Load configuration from a specific path
    pub fn load_from(config_path: &std::path::Path) -> Result<Self> {
        match fs::symlink_metadata(config_path) {
            Ok(_) => {
                info!("Using the settings in {}", config_path.display());
                Self::read_from(config_path)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                info!(
                    "Config file not found, creating default config at {:?}",
                    config_path
                );
                let config = Self::default();
                config.save_to(config_path)?;
                Ok(config)
            }
            Err(error) => {
                Err(error).with_context(|| format!("Failed to inspect config at {:?}", config_path))
            }
        }
    }

    /// Read existing configuration at a specific path, including on reload, without creating or
    /// replacing any files. If the selected profile doesn't exist, the first one is selected.
    pub fn read_from(config_path: &std::path::Path) -> Result<Self> {
        let contents = fs::read_to_string(config_path)
            .with_context(|| format!("Failed to read config from {:?}", config_path))?;

        let mut config: Config = serde_json::from_str(&contents)
            .with_context(|| format!("Failed to parse JSON from {:?}", config_path))?;

        let Some(first) = config.profiles.first() else {
            anyhow::bail!("{config_path:?} does not contain any profiles");
        };
        if config.get_active_profile().is_none() {
            let (missing, first) = (&config.global.selected_profile, first.profile_name.clone());
            warn!(%missing, %first, "The selected profile does not exist; using the first one");
            config.global.selected_profile = first;
        }

        debug!(path = ?config_path, profile_count = config.profiles.len(), "Loaded config");
        Ok(config)
    }

    pub fn profile(&self, name: &str) -> Option<&Profile> {
        self.profiles.iter().find(|p| p.profile_name == name)
    }

    pub fn profile_mut(&mut self, name: &str) -> Option<&mut Profile> {
        self.profiles.iter_mut().find(|p| p.profile_name == name)
    }

    pub fn get_active_profile(&self) -> Option<&Profile> {
        self.profile(&self.global.selected_profile)
    }

    /// Where the active profile is in the list. Loading a configuration makes sure there is one.
    pub fn active_profile_idx(&self) -> usize {
        self.profiles
            .iter()
            .position(|p| p.profile_name == self.global.selected_profile)
            .unwrap_or(0)
    }

    pub fn get_active_profile_mut(&mut self) -> Option<&mut Profile> {
        self.profiles
            .iter_mut()
            .find(|p| p.profile_name == self.global.selected_profile)
    }

    /// Atomically save configuration to a specific path.
    /// Structural changes take effect when the Manager restarts the daemon.
    pub fn save_to(&self, config_path: &std::path::Path) -> Result<()> {
        self.validate_structure()?;

        self.validate_profile_names()
            .map_err(|err| anyhow::anyhow!(err))
            .context("Configuration has invalid profile names")?;

        self.validate_cycle_group_names()
            .map_err(|err| anyhow::anyhow!(err))?;

        let json = serde_json::to_vec_pretty(self).context("Failed to serialize config to JSON")?;

        crate::config::write_atomically(config_path, &json)
            .with_context(|| format!("Failed to write config to {:?}", config_path))?;

        debug!(path = ?config_path, "Saved config");
        Ok(())
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            global: GlobalSettings::default(),
            profiles: default_profiles(),
        }
    }
}

#[cfg(test)]
mod tests;
