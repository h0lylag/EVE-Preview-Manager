use crate::common::types::{CharacterSettings, SourceIdentity};
use crate::config::profile::{Config, Profile};

/// Where one profile's previews are, apart from how the editor has them.
///
/// What is unsaved follows from comparing: a preview whose `reported` geometry isn't the `saved` one
/// was moved on the screen, and one that the editor has elsewhere than `reported` was edited there.
/// Only the positions and sizes in these profiles are used.
pub(super) struct ProfileLayout {
    /// As the file had them when it was last loaded or saved.
    saved: Profile,
    /// The same, with what the daemon has reported since.
    pub(super) reported: Profile,
}

impl ProfileLayout {
    pub(super) fn new(saved: Profile, reported: Profile) -> Self {
        Self { saved, reported }
    }

    /// The layouts of a configuration that is the same in the file.
    pub(super) fn all_saved(config: &Config) -> Vec<Self> {
        let profiles = config.profiles.iter();
        profiles
            .map(|profile| Self::new(profile.clone(), profile.clone()))
            .collect()
    }

    pub(super) fn profile_name(&self) -> &str {
        &self.saved.profile_name
    }

    /// Every preview that was moved, resized or first seen since the last save: its saved
    /// settings, if any, and the reported ones.
    fn moves(
        &self,
    ) -> impl Iterator<
        Item = (
            SourceIdentity,
            Option<&CharacterSettings>,
            &CharacterSettings,
        ),
    > {
        self.reported.thumbnails().filter_map(|(source, reported)| {
            let saved = self.saved.thumbnail_settings(&source);
            let moved = saved.is_none_or(|saved| {
                saved.position() != reported.position() || saved.dimensions != reported.dimensions
            });
            moved.then_some((source, saved, reported))
        })
    }

    pub(super) fn has_moves(&self) -> bool {
        self.moves().next().is_some()
    }

    /// Put the moves into the file's profile, leaving everything that didn't move as it is there.
    /// A preview that was removed from the file stays removed, and a custom source whose rule isn't
    /// saved waits for the save that adds the rule.
    pub(super) fn store_moves(&self, disk: &mut Profile) -> bool {
        let mut changed = false;
        for (source, saved, reported) in self.moves() {
            let removed = saved.is_some() && disk.thumbnail_settings(&source).is_none();
            if !removed && disk.accepts_thumbnail(&source) {
                changed |= disk.take_reported_thumbnail_spatial(
                    &source,
                    saved,
                    reported.position(),
                    reported.dimensions,
                );
            }
        }
        changed
    }

    /// Put only previews that the file has never had into its profile.
    pub(super) fn store_new_previews(&self, disk: &mut Profile) -> bool {
        let mut changed = false;
        for (source, saved, reported) in self.moves() {
            if saved.is_none()
                && disk.thumbnail_settings(&source).is_none()
                && disk.accepts_thumbnail(&source)
            {
                changed |= disk.update_thumbnail_spatial(
                    &source,
                    reported.position(),
                    reported.dimensions,
                );
            }
        }
        changed
    }

    pub(super) fn mark_saved(&mut self) {
        self.saved.clone_from(&self.reported);
    }

    /// Give `profile` the file's positions and sizes, except for the ones set in the editor.
    pub(super) fn undo_moves(&self, profile: &mut Profile, disk: &Profile) {
        profile.restore_unedited_thumbnail_spatial(disk, &self.reported);
    }

    /// The daemon shows the file's layout again: forget the moves here and in the editor.
    pub(super) fn follow_file(&mut self, editor: &mut Profile, disk: &Profile) {
        self.undo_moves(editor, disk);
        self.saved.restore_saved_thumbnail_spatial(disk);
        self.reported.restore_saved_thumbnail_spatial(disk);
    }
}
