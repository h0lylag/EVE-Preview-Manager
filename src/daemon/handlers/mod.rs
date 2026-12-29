pub(super) mod input;
pub(super) mod state;
pub(super) mod window;

use super::source_registry::SourceRegistry;
use crate::config::DisplayConfig;
use x11rb::protocol::xproto::Window;

/// Select every tracked source window that should be minimized after activation.
/// Preview rendering is intentionally irrelevant; thumbnails are only used later
/// for optional border cleanup.
pub(super) fn source_windows_to_minimize(
    sources: &SourceRegistry,
    display_config: &DisplayConfig,
    activated_window: Window,
) -> Vec<Window> {
    sources
        .windows()
        .filter(|&source_window| {
            if source_window == activated_window {
                return false;
            }

            // Live identity first; logged-out EVE clients use their remembered character.
            let settings = sources
                .effective_identity(source_window)
                .and_then(|identity| display_config.settings_for(identity.kind, &identity.name));

            !settings.is_some_and(|settings| settings.exempt_from_minimize)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::types::CharacterSettings;
    use crate::config::DaemonConfig;
    use crate::config::profile::Profile;
    use crate::daemon::source_registry::TrackedSource;
    use std::collections::HashMap;

    fn test_display_config() -> DisplayConfig {
        let profile = Profile {
            thumbnail_enabled: false,
            ..Profile::default()
        };

        DaemonConfig {
            profile,
            profile_hotkeys: HashMap::new(),
            runtime_hidden: false,
        }
        .build_display_config()
    }

    fn exempt_settings() -> CharacterSettings {
        let mut settings = CharacterSettings::new(0, 0, 240, 135);
        settings.exempt_from_minimize = true;
        settings
    }

    #[test]
    fn minimization_uses_tracked_windows_when_rendering_is_disabled() {
        let mut sources = SourceRegistry::default();
        sources.register(1, TrackedSource::eve("Active"));
        sources.register(2, TrackedSource::eve("Other"));

        let display_config = test_display_config();
        assert!(!display_config.enabled);

        assert_eq!(
            source_windows_to_minimize(&sources, &display_config, 1),
            vec![2]
        );
    }

    #[test]
    fn minimization_uses_typed_settings_for_same_name_sources() {
        let mut sources = SourceRegistry::default();
        sources.register(1, TrackedSource::eve("Active"));
        sources.register(2, TrackedSource::eve("Shared"));
        sources.register(3, TrackedSource::custom("Shared"));

        let mut display_config = test_display_config();
        display_config
            .character_settings
            .insert("Shared".to_string(), CharacterSettings::new(0, 0, 240, 135));
        display_config
            .custom_source_settings
            .insert("Shared".to_string(), exempt_settings());

        assert_eq!(
            source_windows_to_minimize(&sources, &display_config, 1),
            vec![2]
        );
    }

    #[test]
    fn minimization_uses_remembered_identity_but_keeps_unidentified_windows() {
        let mut sources = SourceRegistry::default();
        sources.register(1, TrackedSource::eve("Active"));
        sources.register(2, TrackedSource::logged_out_after("Remembered"));
        sources.register(3, TrackedSource::eve(""));

        let mut display_config = test_display_config();
        display_config
            .character_settings
            .insert("Remembered".to_string(), exempt_settings());

        assert_eq!(
            source_windows_to_minimize(&sources, &display_config, 1),
            vec![3]
        );
    }
}
