use crate::common::constants::manager_ui::*;
use crate::config::profile::Config;
use crate::manager::state::{ProfileChange, ProfileDetails, SharedState};
use eframe::egui;

#[derive(Default)]
pub struct ProfileSelector {
    /// The profile chosen in the list, which is not active until it is loaded. The buttons act
    /// on it.
    pending_profile_idx: Option<usize>,
    dialog: Option<Dialog>,
}

/// The open dialog, with the profile it is about and the text fields.
#[derive(Debug, PartialEq)]
enum Dialog {
    New(ProfileDetails),
    Duplicate(usize, ProfileDetails),
    Edit(usize, ProfileDetails),
    Delete(usize),
}

impl Dialog {
    /// Whether the profile it is about can still be changed as it says.
    fn is_possible(&self, config: &Config) -> bool {
        match self {
            Self::New(_) => true,
            Self::Duplicate(idx, _) | Self::Edit(idx, _) => *idx < config.profiles.len(),
            Self::Delete(idx) => *idx < config.profiles.len() && config.profiles.len() > 1,
        }
    }

    fn title(&self) -> &'static str {
        match self {
            Self::New(_) => "New Profile",
            Self::Duplicate(..) => "Duplicate Profile",
            Self::Edit(..) => "Edit Profile",
            Self::Delete(_) => "Confirm Delete",
        }
    }

    fn confirm_label(&self) -> &'static str {
        match self {
            Self::New(_) => "Create",
            Self::Duplicate(..) => "Duplicate",
            Self::Edit(..) => "Save",
            Self::Delete(_) => "Delete",
        }
    }

    /// Render what to confirm, and return what confirming it does.
    fn contents(&mut self, ui: &mut egui::Ui, config: &Config) -> Option<ProfileChange> {
        match self {
            Self::New(details) => details_ui(ui, config, None, details).map(ProfileChange::Create),
            Self::Duplicate(idx, details) => details_ui(ui, config, None, details)
                .map(|details| ProfileChange::Duplicate(*idx, details)),
            Self::Edit(idx, details) => details_ui(ui, config, Some(*idx), details)
                .map(|details| ProfileChange::Edit(*idx, details)),
            Self::Delete(idx) => {
                let name = &config.profiles[*idx].profile_name;
                ui.label(format!("Delete profile '{name}'?"));
                ui.colored_label(egui::Color32::from_rgb(200, 0, 0), "This cannot be undone!");
                Some(ProfileChange::Delete(*idx))
            }
        }
    }
}

/// Edit the name and description of the profile at `idx`, or of a new one. Returns them if the
/// name can be used.
fn details_ui(
    ui: &mut egui::Ui,
    config: &Config,
    idx: Option<usize>,
    details: &mut ProfileDetails,
) -> Option<ProfileDetails> {
    ui.label("Profile Name:");
    ui.text_edit_singleline(&mut details.name);
    let name = config.validate_profile_name(idx, &details.name);
    if let Err(err) = &name
        && !details.name.is_empty()
    {
        ui.colored_label(egui::Color32::RED, err);
    }

    ui.label("Description (optional):");
    ui.text_edit_singleline(&mut details.description);

    Some(ProfileDetails {
        name: name.ok()?,
        description: details.description.clone(),
    })
}

impl ProfileSelector {
    /// Replace config and its profile UI state together, only after a successful read.
    pub fn reload_config(&mut self, state: &mut SharedState) -> anyhow::Result<()> {
        state.discard_changes()?;
        *self = Self::default();
        Ok(())
    }

    /// The profile that the list shows: the one chosen in it, or else the active one.
    fn displayed_idx(&mut self, config: &Config) -> Option<usize> {
        let active = config.active_profile_idx();
        let exists = |idx: &usize| *idx < config.profiles.len();
        self.pending_profile_idx = self
            .pending_profile_idx
            .filter(|idx| *idx != active && exists(idx));
        Some(self.pending_profile_idx.unwrap_or(active)).filter(exists)
    }

    /// Render just the dropdown group box with Load button. Returns the profile to load.
    pub fn render_dropdown(&mut self, ui: &mut egui::Ui, config: &Config) -> Option<usize> {
        let mut load = None;

        ui.group(|ui| {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("Profile:").strong());

                let mut displayed = self.displayed_idx(config);
                let name = displayed.map_or("No profile selected", |idx| {
                    config.profiles[idx].profile_name.as_str()
                });
                egui::ComboBox::from_id_salt(("profile_selector", config.profiles.len()))
                    .selected_text(name)
                    .show_ui(ui, |ui| {
                        for (idx, profile) in config.profiles.iter().enumerate() {
                            let label = if profile.profile_description.is_empty() {
                                profile.profile_name.clone()
                            } else {
                                format!(
                                    "{} - {}",
                                    profile.profile_name, profile.profile_description
                                )
                            };

                            if ui
                                .selectable_value(&mut displayed, Some(idx), label)
                                .clicked()
                            {
                                self.pending_profile_idx = displayed;
                            }
                        }
                    });

                // Only another profile than the active one can be loaded.
                let loadable = self
                    .pending_profile_idx
                    .filter(|idx| *idx != config.active_profile_idx())
                    .filter(|_| config.validate_profile_names().is_ok());
                if ui
                    .add_enabled(loadable.is_some(), egui::Button::new("⬇ Load"))
                    .clicked()
                {
                    self.pending_profile_idx = None;
                    load = loadable;
                }
            });
        });

        load
    }

    /// Render the profile management buttons (New, Duplicate, Edit, Delete). They are disabled
    /// while a dialog is open.
    pub fn render_buttons(&mut self, ui: &mut egui::Ui, config: &Config) {
        let displayed = self.displayed_idx(config);
        let dialog_open = self.dialog.is_some();

        ui.horizontal(|ui| {
            if dialog_open {
                ui.disable();
            }
            let mut button = |label: &str, dialog: Option<Dialog>| {
                let dialog = dialog.filter(|dialog| dialog.is_possible(config));
                let button = egui::Button::new(label);
                if ui.add_enabled(dialog.is_some(), button).clicked() {
                    self.dialog = dialog;
                }
            };
            let details = |idx: usize, suffix: &str| {
                let profile = &config.profiles[idx];
                ProfileDetails {
                    name: format!("{}{suffix}", profile.profile_name),
                    description: profile.profile_description.clone(),
                }
            };
            button("➕ New", Some(Dialog::New(ProfileDetails::default())));
            button(
                "📋 Duplicate",
                displayed.map(|idx| Dialog::Duplicate(idx, details(idx, " (copy)"))),
            );
            button(
                "✏ Edit",
                displayed.map(|idx| Dialog::Edit(idx, details(idx, ""))),
            );
            button("🗑 Delete", displayed.map(Dialog::Delete));

            if config.profiles.len() == 1 {
                ui.label("(Cannot delete last profile)");
            }
        });

        if let Err(err) = config.validate_profile_names() {
            ui.colored_label(egui::Color32::RED, err);
        }
    }

    /// Render the open dialog, if any, and return what the user confirmed in it.
    pub fn render_dialog(&mut self, ctx: &egui::Context, config: &Config) -> Option<ProfileChange> {
        // A dialog whose profile is gone must not go on with another one.
        let dialog = self.dialog.take();
        let mut dialog = dialog.filter(|dialog| dialog.is_possible(config))?;

        let mut change = None;
        let (mut confirmed, mut cancelled) = (false, false);
        egui::Window::new(dialog.title())
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                change = dialog.contents(ui, config);
                ui.add_space(ITEM_SPACING);
                ui.horizontal(|ui| {
                    let confirm = egui::Button::new(dialog.confirm_label());
                    confirmed = ui.add_enabled(change.is_some(), confirm).clicked();
                    cancelled = ui.button("Cancel").clicked();
                });
            });

        if confirmed {
            self.pending_profile_idx = None;
            return change;
        }
        if !cancelled {
            self.dialog = Some(dialog);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::profile::Profile;

    fn config_with_names(names: &[&str]) -> Config {
        let mut config = Config {
            profiles: names
                .iter()
                .map(|name| Profile::default_with_name((*name).into(), String::new()))
                .collect(),
            ..Config::default()
        };
        config.global.selected_profile = names.first().copied().unwrap_or_default().into();
        config
    }

    fn draft() -> ProfileDetails {
        ProfileDetails {
            name: "Draft".into(),
            description: "Unsaved description".into(),
        }
    }

    /// What the user did in one frame: the profile to load, and the confirmed dialog.
    type Outcome = (Option<usize>, Option<ProfileChange>);

    fn frame(
        ctx: &egui::Context,
        selector: &mut ProfileSelector,
        config: &Config,
        events: Vec<egui::Event>,
    ) -> (Outcome, egui::FullOutput) {
        let mut outcome = (None, None);
        let mut output = ctx.run_ui(
            egui::RawInput {
                events,
                ..Default::default()
            },
            |ui| {
                // Clear of the dialogs, which open at the top and would take the clicks.
                ui.add_space(400.0);
                let load = selector.render_dropdown(ui, config);
                selector.render_buttons(ui, config);
                outcome = (load, selector.render_dialog(ui.ctx(), config));
            },
        );
        output.textures_delta.clear();
        (outcome, output)
    }

    fn click(
        ctx: &egui::Context,
        selector: &mut ProfileSelector,
        config: &Config,
        label: &str,
    ) -> Outcome {
        // Let newly opened windows finish their sizing pass before clicking.
        frame(ctx, selector, config, vec![]);
        let (_, output) = frame(ctx, selector, config, vec![]);
        let position = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::epaint::Shape::Text(text) if text.galley.text() == label => {
                    Some(text.pos + text.galley.rect.center().to_vec2())
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing UI label: {label}"));
        let events = vec![
            egui::Event::PointerMoved(position),
            egui::Event::PointerButton {
                pos: position,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos: position,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ];
        frame(ctx, selector, config, events).0
    }

    #[test]
    fn reload_clears_profile_targets_for_shorter_and_same_length_configs() {
        for names in [
            &["Restored"][..],
            &[
                "First replacement",
                "Second replacement",
                "Third replacement",
            ][..],
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.json");
            let mut state =
                SharedState::at_path(config_with_names(&["First", "Second", "Third"]), &path);
            let mut selector = ProfileSelector {
                pending_profile_idx: Some(2),
                dialog: Some(Dialog::Edit(2, draft())),
            };
            let replacement = config_with_names(names);
            replacement.save_to(&path).unwrap();

            selector.reload_config(&mut state).unwrap();
            let ctx = egui::Context::default();
            let (outcome, _) = frame(&ctx, &mut selector, &state.config, vec![]);

            assert_eq!(
                (selector.pending_profile_idx, selector.dialog),
                (None, None)
            );
            assert_eq!(outcome, (None, None));
            assert_eq!(
                serde_json::to_value(&state.config).unwrap(),
                serde_json::to_value(replacement).unwrap()
            );
        }
    }

    #[test]
    fn failed_reload_preserves_profile_ui_and_unsaved_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, b"{broken").unwrap();
        let mut state =
            SharedState::at_path(config_with_names(&["First", "Second", "Third"]), &path);
        state.settings_changed = true;
        let before = serde_json::to_value(&state.config).unwrap();
        let mut selector = ProfileSelector {
            pending_profile_idx: Some(2),
            dialog: Some(Dialog::Edit(2, draft())),
        };

        assert!(selector.reload_config(&mut state).is_err());

        assert_eq!(selector.pending_profile_idx, Some(2));
        assert_eq!(selector.dialog, Some(Dialog::Edit(2, draft())));
        assert_eq!(serde_json::to_value(&state.config).unwrap(), before);
        assert!(state.settings_changed && state.config_load_error.is_some());
        assert_eq!(std::fs::read(path).unwrap(), b"{broken");
    }

    #[test]
    fn a_dialog_about_a_missing_profile_closes() {
        let missing = usize::MAX;
        for names in [&[][..], &["First", "Second"][..]] {
            let ctx = egui::Context::default();
            let config = config_with_names(names);
            for dialog in [
                Dialog::Duplicate(missing, draft()),
                Dialog::Edit(missing, draft()),
                Dialog::Delete(missing),
            ] {
                let mut selector = ProfileSelector {
                    pending_profile_idx: Some(missing),
                    dialog: Some(dialog),
                };
                let (outcome, _) = frame(&ctx, &mut selector, &config, vec![]);
                assert_eq!(outcome, (None, None));
                assert_eq!(
                    (selector.pending_profile_idx, selector.dialog),
                    (None, None)
                );
            }
        }
    }

    #[test]
    fn without_a_profile_only_a_new_one_can_be_made() {
        let ctx = egui::Context::default();
        let config = config_with_names(&[]);
        let mut selector = ProfileSelector::default();
        for label in ["📋 Duplicate", "✏ Edit", "🗑 Delete", "⬇ Load"] {
            let outcome = click(&ctx, &mut selector, &config, label);
            assert_eq!((outcome, &selector.dialog), ((None, None), &None));
        }
        click(&ctx, &mut selector, &config, "➕ New");
        assert_eq!(
            selector.dialog,
            Some(Dialog::New(ProfileDetails::default()))
        );
    }

    #[test]
    fn the_buttons_act_on_the_profile_chosen_in_the_list() {
        let ctx = egui::Context::default();
        let config = config_with_names(&["First", "Second"]);
        let choose = |idx| ProfileSelector {
            pending_profile_idx: Some(idx),
            dialog: None,
        };
        let mut selector = choose(1);
        assert_eq!(
            click(&ctx, &mut selector, &config, "⬇ Load"),
            (Some(1), None)
        );
        assert_eq!(selector.pending_profile_idx, None);

        let details = |name: &str| ProfileDetails {
            name: name.into(),
            description: String::new(),
        };
        for (button, confirm, change) in [
            (
                "📋 Duplicate",
                "Duplicate",
                ProfileChange::Duplicate(1, details("Second (copy)")),
            ),
            ("✏ Edit", "Save", ProfileChange::Edit(1, details("Second"))),
            ("🗑 Delete", "Delete", ProfileChange::Delete(1)),
        ] {
            let mut selector = choose(1);
            click(&ctx, &mut selector, &config, button);
            click(&ctx, &mut selector, &config, "Cancel");
            assert_eq!(selector.dialog, None);
            assert_eq!(selector.pending_profile_idx, Some(1));

            click(&ctx, &mut selector, &config, button);
            let outcome = click(&ctx, &mut selector, &config, confirm);
            assert_eq!(outcome, (None, Some(change)));
            assert_eq!(
                (selector.pending_profile_idx, selector.dialog),
                (None, None)
            );
        }
    }

    #[test]
    fn the_last_profile_cannot_be_deleted() {
        let ctx = egui::Context::default();
        let config = config_with_names(&["First"]);
        let mut selector = ProfileSelector::default();
        click(&ctx, &mut selector, &config, "🗑 Delete");
        assert_eq!(selector.dialog, None);
        // Nor by a dialog that was already open.
        selector.dialog = Some(Dialog::Delete(0));
        let (outcome, _) = frame(&ctx, &mut selector, &config, vec![]);
        assert_eq!((outcome, selector.dialog), ((None, None), None));
    }

    #[test]
    fn a_name_that_is_taken_cannot_be_confirmed() {
        let ctx = egui::Context::default();
        let config = config_with_names(&["First", "Second"]);
        for (dialog, confirm) in [
            (Dialog::New as fn(ProfileDetails) -> Dialog, "Create"),
            (|details| Dialog::Duplicate(0, details), "Duplicate"),
            (|details| Dialog::Edit(0, details), "Save"),
        ] {
            for (name, accepted) in [("second", false), (" ", false), (" Third ", true)] {
                let details = ProfileDetails {
                    name: name.into(),
                    description: String::new(),
                };
                let mut selector = ProfileSelector {
                    pending_profile_idx: None,
                    dialog: Some(dialog(details)),
                };
                let (_, change) = click(&ctx, &mut selector, &config, confirm);
                assert_eq!(change.is_some(), accepted, "{confirm} {name:?}");
                assert_eq!(selector.dialog.is_none(), accepted);
            }
        }
    }

    #[test]
    fn an_open_dialog_keeps_the_others_closed_until_it_is_done() {
        let ctx = egui::Context::default();
        let config = config_with_names(&["First", "Second"]);
        let mut selector = ProfileSelector {
            pending_profile_idx: None,
            dialog: Some(Dialog::Edit(0, draft())),
        };
        for other in ["➕ New", "📋 Duplicate", "🗑 Delete"] {
            click(&ctx, &mut selector, &config, other);
            assert_eq!(selector.dialog, Some(Dialog::Edit(0, draft())));
        }
        let outcome = click(&ctx, &mut selector, &config, "Save");
        assert_eq!(outcome, (None, Some(ProfileChange::Edit(0, draft()))));
    }
}
