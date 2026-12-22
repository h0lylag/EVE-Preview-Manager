use super::CharactersState;
use crate::common::constants::manager_ui::*;
use crate::config::profile::Profile;
use crate::manager::components::color_edit;
use crate::manager::components::hotkey_settings::HotkeySettingsState;
use eframe::egui;

pub struct ThemeDefaults {
    pub active_border_color: String,
    pub active_border_size: u16,
    pub inactive_border_color: String,
    pub inactive_border_size: u16,
    pub text_color: String,
}

pub fn render_character_editor_column(
    ui: &mut egui::Ui,
    profile: &mut Profile,
    state: &mut CharactersState,
    hotkey_state: &mut HotkeySettingsState,
    changed: &mut bool,
) {
    ui.group(|ui| {
        ui.set_min_width(ui.available_width());
        ui.heading("Character Manager");
        ui.label(
            egui::RichText::new("Edit settings for all known characters.")
                .weak()
                .small(),
        );
        ui.add_space(ITEM_SPACING);

        // Capture defaults before mutable borrow of profile
        let defaults = ThemeDefaults {
            active_border_color: profile.thumbnail_active_border_color.clone(),
            active_border_size: profile.thumbnail_active_border_size,
            inactive_border_color: profile.thumbnail_inactive_border_color.clone(),
            inactive_border_size: profile.thumbnail_inactive_border_size,
            text_color: profile.thumbnail_text_color.clone(),
        };

        egui::ScrollArea::vertical()
            .id_salt("char_editor_scroll")
            .show(ui, |ui| {
                // Get all known characters (keys from character_thumbnails)
                let mut char_names: Vec<String> =
                    profile.character_thumbnails.keys().cloned().collect();
                // Case-insensitive sort
                char_names.sort_by_key(|a| a.to_lowercase());
                let mut to_delete = Vec::new();

                for character in char_names {
                    // Ensure CharacterSettings entry exists
                    let settings = profile
                        .character_thumbnails
                        .entry(character.clone())
                        .or_insert_with(|| {
                            crate::common::types::CharacterSettings::new(0, 0, 0, 0)
                        });

                    let is_expanded = *state.expanded_rows.get(&character).unwrap_or(&false);

                    // Minimalist Layout
                    ui.horizontal(|ui| {
                        let icon = if is_expanded { "v" } else { ">" };
                        if ui.small_button(icon).clicked() {
                            state.expanded_rows.insert(character.clone(), !is_expanded);
                        }

                        ui.label(&character);

                        // Show Alias in parentheses
                        if let Some(alias) = &settings.alias
                            && !alias.is_empty()
                        {
                            ui.label(egui::RichText::new(format!("({})", alias)));
                        }

                        // Show Hotkey in brackets
                        if let Some(binding) = profile.character_hotkeys.get(&character) {
                            ui.label(egui::RichText::new(format!("[{}]", binding.display_name())));
                        }

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .small_button("🗑")
                                .on_hover_text("Remove Character")
                                .clicked()
                            {
                                to_delete.push(character.clone());
                                *changed = true;
                            }
                        });
                    });

                    if is_expanded {
                        ui.indent("details", |ui| {
                            ui.add_space(4.0);

                            egui::Grid::new(format!("grid_edit_{}", character))
                                .num_columns(2)
                                .spacing([10.0, 4.0])
                                .show(ui, |ui| {
                                    // Alias
                                    ui.label("Alias:");
                                    let mut alias = settings.alias.clone().unwrap_or_default();
                                    if ui
                                        .add(
                                            egui::TextEdit::singleline(&mut alias)
                                                .hint_text("Display Name"),
                                        )
                                        .changed()
                                    {
                                        settings.alias =
                                            if alias.is_empty() { None } else { Some(alias) };
                                        *changed = true;
                                    }
                                    ui.end_row();

                                    // Notes
                                    ui.label("Notes:");
                                    let mut notes = settings.notes.clone().unwrap_or_default();
                                    if ui
                                        .add(
                                            egui::TextEdit::multiline(&mut notes)
                                                .desired_rows(2)
                                                .hint_text("Optional notes..."),
                                        )
                                        .changed()
                                    {
                                        settings.notes =
                                            if notes.is_empty() { None } else { Some(notes) };
                                        *changed = true;
                                    }
                                    ui.end_row();

                                    // Hotkey Binding
                                    ui.label("Hotkey:");
                                    ui.horizontal(|ui| {
                                        if let Some(binding) =
                                            profile.character_hotkeys.get(&character)
                                        {
                                            ui.label(
                                                egui::RichText::new(binding.display_name())
                                                    .strong()
                                                    .color(ui.style().visuals.text_color()),
                                            );
                                        } else {
                                            ui.label(
                                                egui::RichText::new("Not set")
                                                    .strong()
                                                    .color(ui.style().visuals.weak_text_color()),
                                            );
                                        }

                                        let bind_text = if hotkey_state.is_capturing_for(&character)
                                        {
                                            "Capturing..."
                                        } else {
                                            "⌨ Bind"
                                        };

                                        if ui.button(bind_text).clicked() {
                                            hotkey_state.start_key_capture_for_character(
                                                character.clone(),
                                                profile.hotkey_backend,
                                            );
                                        }

                                        if profile.character_hotkeys.contains_key(&character)
                                            && ui
                                                .small_button("✖")
                                                .on_hover_text("Clear binding")
                                                .clicked()
                                        {
                                            profile.character_hotkeys.remove(&character);
                                            *changed = true;
                                        }
                                    });
                                    ui.end_row();

                                    // Overrides Section
                                    render_overrides_section(
                                        ui, &character, settings, &defaults, state, changed,
                                    );
                                });
                            ui.add_space(8.0);
                        });
                        ui.add_space(4.0);
                    }
                }

                // Perform deferred deletion
                for char_to_delete in to_delete {
                    profile.character_thumbnails.remove(&char_to_delete);
                    profile.character_hotkeys.remove(&char_to_delete);
                    for group in &mut profile.cycle_groups {
                        group.cycle_list.retain(|slot| match slot {
                            crate::config::profile::CycleSlot::Eve(name) => name != &char_to_delete,
                            crate::config::profile::CycleSlot::Source(name) => {
                                name != &char_to_delete
                            }
                        });
                    }
                }

                if profile.character_thumbnails.is_empty() {
                    ui.label(
                        egui::RichText::new(
                            "No characters found.\nLog in to EVE Online clients to populate this list.",
                        )
                        .weak()
                        .italics(),
                    );
                }
            });
        });
}

pub fn render_overrides_section(
    ui: &mut egui::Ui,
    character_name: &str,
    settings: &mut crate::common::types::CharacterSettings,
    defaults: &ThemeDefaults,
    state: &mut CharactersState,
    changed: &mut bool,
) {
    ui.label("Overrides:");
    ui.vertical(|ui| {
        // Active Border
        ui.horizontal(|ui| {
            ui.label("Active Border:");
            let mut active_custom = settings.override_active_border_color.is_some()
                || settings.override_active_border_size.is_some();
            let cached = state
                .cached_overrides
                .entry(character_name.to_string())
                .or_default();

            if ui.checkbox(&mut active_custom, "Enabled").changed() {
                if active_custom {
                    if settings.override_active_border_color.is_none() {
                        settings.override_active_border_color = cached
                            .active_border_color
                            .clone()
                            .or_else(|| Some(defaults.active_border_color.clone()));
                    }
                    if settings.override_active_border_size.is_none() {
                        settings.override_active_border_size = cached
                            .active_border_size
                            .or(Some(defaults.active_border_size));
                    }
                } else {
                    cached.active_border_color = settings.override_active_border_color.clone();
                    cached.active_border_size = settings.override_active_border_size;
                    settings.override_active_border_color = None;
                    settings.override_active_border_size = None;
                }
                *changed = true;
            }
        });

        // Active Border Settings (Indented)
        if settings.override_active_border_color.is_some()
            || settings.override_active_border_size.is_some()
        {
            ui.indent("active_border_details", |ui| {
                // Color
                ui.horizontal(|ui| {
                    ui.label("Color:");
                    let mut color = settings
                        .override_active_border_color
                        .clone()
                        .unwrap_or_else(|| defaults.active_border_color.clone());
                    if color_edit::ui(ui, &mut color) {
                        settings.override_active_border_color = Some(color);
                        *changed = true;
                    }
                });

                // Size
                ui.horizontal(|ui| {
                    ui.label("Size:");
                    if let Some(ref mut size) = settings.override_active_border_size
                        && ui.add(egui::DragValue::new(size).range(1..=20)).changed()
                    {
                        *changed = true;
                    }
                });
            });
        }

        // Inactive Border
        ui.horizontal(|ui| {
            ui.label("Inactive Border:");
            let mut inactive_custom = settings.override_inactive_border_color.is_some()
                || settings.override_inactive_border_size.is_some();
            let cached = state
                .cached_overrides
                .entry(character_name.to_string())
                .or_default();

            if ui.checkbox(&mut inactive_custom, "Enabled").changed() {
                if inactive_custom {
                    if settings.override_inactive_border_color.is_none() {
                        settings.override_inactive_border_color = cached
                            .inactive_border_color
                            .clone()
                            .or_else(|| Some(defaults.inactive_border_color.clone()));
                    }
                    if settings.override_inactive_border_size.is_none() {
                        settings.override_inactive_border_size = cached
                            .inactive_border_size
                            .or(Some(defaults.inactive_border_size));
                    }
                } else {
                    cached.inactive_border_color = settings.override_inactive_border_color.clone();
                    cached.inactive_border_size = settings.override_inactive_border_size;
                    settings.override_inactive_border_color = None;
                    settings.override_inactive_border_size = None;
                }
                *changed = true;
            }
        });

        // Inactive Border Settings (Indented)
        if settings.override_inactive_border_color.is_some()
            || settings.override_inactive_border_size.is_some()
        {
            ui.indent("inactive_border_details", |ui| {
                // Color
                ui.horizontal(|ui| {
                    ui.label("Color:");
                    let mut color = settings
                        .override_inactive_border_color
                        .clone()
                        .unwrap_or_else(|| defaults.inactive_border_color.clone());
                    if color_edit::ui(ui, &mut color) {
                        settings.override_inactive_border_color = Some(color);
                        *changed = true;
                    }
                });

                // Size
                ui.horizontal(|ui| {
                    ui.label("Size:");
                    if let Some(ref mut size) = settings.override_inactive_border_size
                        && ui.add(egui::DragValue::new(size).range(1..=20)).changed()
                    {
                        *changed = true;
                    }
                });
            });
        }

        // Text Color
        ui.horizontal(|ui| {
            ui.label("Text Color:");
            let mut text_color_enabled = settings.override_text_color.is_some();
            let cached = state
                .cached_overrides
                .entry(character_name.to_string())
                .or_default();

            if ui.checkbox(&mut text_color_enabled, "Enabled").changed() {
                if text_color_enabled {
                    settings.override_text_color = cached
                        .text_color
                        .clone()
                        .or_else(|| Some(defaults.text_color.clone()));
                } else {
                    cached.text_color = settings.override_text_color.clone();
                    settings.override_text_color = None;
                }
                *changed = true;
            }
        });

        // Text Color Settings (Indented)
        if let Some(color) = &mut settings.override_text_color {
            ui.indent("text_color_details", |ui| {
                ui.horizontal(|ui| {
                    ui.label("Color:");
                    *changed |= color_edit::ui(ui, color);
                });
            });
        }

        // Preview Mode (Static Mode)
        ui.horizontal(|ui| {
            ui.label("Static Mode:");
            let mut is_static = matches!(
                settings.preview_mode,
                crate::common::types::PreviewMode::Static { .. }
            );

            if ui.checkbox(&mut is_static, "Enabled").changed() {
                if is_static {
                    // Enable Static Mode (Default to Black)
                    settings.preview_mode = crate::common::types::PreviewMode::Static {
                        color: "#000000".to_string(),
                    };
                } else {
                    // Disable Static Mode (Revert to Live)
                    settings.preview_mode = crate::common::types::PreviewMode::Live;
                }
                *changed = true;
            }
        });

        // Static Mode Settings (Indented)
        if let crate::common::types::PreviewMode::Static { ref mut color } = settings.preview_mode {
            ui.indent("static_mode_details", |ui| {
                ui.horizontal(|ui| {
                    ui.label("Color:");
                    *changed |= color_edit::ui(ui, color);
                });
            });
        }

        ui.add_space(4.0);

        // Minimize Exemption
        ui.horizontal(|ui| {
            ui.label("Minimize Exemption:");
            let mut is_exempt = settings.exempt_from_minimize;

            if ui.checkbox(&mut is_exempt, "Enabled").changed() {
                settings.exempt_from_minimize = is_exempt;
                *changed = true;
            }
        });

        // Preview Visibility Override
        ui.horizontal(|ui| {
            ui.label("Preview Visibility:");

            // Map Option<bool> to a display label
            let current_label = match settings.override_render_preview {
                None => "Default",
                Some(true) => "Always Show",
                Some(false) => "Always Hide",
            };

            egui::ComboBox::from_id_salt(format!("preview_vis_{}", character_name))
                .selected_text(current_label)
                .show_ui(ui, |ui| {
                    if ui
                        .selectable_value(&mut settings.override_render_preview, None, "Default")
                        .changed()
                    {
                        *changed = true;
                    }
                    if ui
                        .selectable_value(
                            &mut settings.override_render_preview,
                            Some(true),
                            "Always Show",
                        )
                        .changed()
                    {
                        *changed = true;
                    }
                    if ui
                        .selectable_value(
                            &mut settings.override_render_preview,
                            Some(false),
                            "Always Hide",
                        )
                        .changed()
                    {
                        *changed = true;
                    }
                });
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_only_overrides_display_inherited_colors_without_creating_color_overrides() {
        let ctx = egui::Context::default();
        let mut settings = crate::common::types::CharacterSettings::new(0, 0, 250, 140);
        settings.override_active_border_size = Some(3);
        settings.override_inactive_border_size = Some(2);
        let before = serde_json::to_value(&settings).unwrap();
        let defaults = ThemeDefaults {
            active_border_color: "#801234AB".into(),
            inactive_border_color: "#00654321".into(),
            active_border_size: 1,
            inactive_border_size: 1,
            text_color: "#FFFFFF".into(),
        };
        let mut state = CharactersState::default();
        for _ in 0..2 {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                let mut changed = false;
                render_overrides_section(
                    ui,
                    "Test",
                    &mut settings,
                    &defaults,
                    &mut state,
                    &mut changed,
                );
                assert!(!changed);
            });
            output.textures_delta.clear();
            for expected in [
                &defaults.active_border_color,
                &defaults.inactive_border_color,
            ] {
                assert!(output.shapes.iter().any(|shape| {
                    matches!(&shape.shape, egui::epaint::Shape::Text(text) if text.galley.text() == expected)
                }), "missing inherited color {expected}");
            }
            assert_eq!(serde_json::to_value(&settings).unwrap(), before);
        }
    }

    /// Runs in debug builds, where egui panics on layout calls that a grid does not support.
    #[test]
    fn expanded_character_rows_render_with_and_without_overrides() {
        let ctx = egui::Context::default();
        let plain = crate::common::types::CharacterSettings::new(0, 0, 250, 140);
        let mut overridden = plain.clone();
        overridden.override_active_border_color = Some("#112233".into());
        overridden.override_active_border_size = Some(3);
        overridden.override_inactive_border_color = Some("#445566".into());
        overridden.override_inactive_border_size = Some(2);
        overridden.override_text_color = Some("#778899".into());
        overridden.preview_mode = crate::common::types::PreviewMode::Static {
            color: "#AABBCC".into(),
        };
        let mut profile = Profile::default();
        let mut state = CharactersState::default();
        for (name, settings) in [("Plain", plain), ("Overridden", overridden)] {
            profile.character_thumbnails.insert(name.into(), settings);
            state.expanded_rows.insert(name.into(), true);
        }
        let mut hotkey_state = HotkeySettingsState::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1200.0, 2000.0),
            )),
            ..Default::default()
        };
        // A grid lays out from the sizes measured in its first frame.
        for _ in 0..2 {
            let mut output = ctx.run_ui(input.clone(), |ui| {
                let mut changed = false;
                render_character_editor_column(
                    ui,
                    &mut profile,
                    &mut state,
                    &mut hotkey_state,
                    &mut changed,
                );
                assert!(!changed);
            });
            output.textures_delta.clear();
            let count = |label: &str| {
                output
                    .shapes
                    .iter()
                    .filter(|shape| {
                        matches!(&shape.shape, egui::epaint::Shape::Text(text) if text.galley.text() == label)
                    })
                    .count()
            };
            // The last row of both editors, and every override of one.
            assert_eq!(count("Preview Visibility:"), 2);
            for color in ["#112233", "#445566", "#778899", "#AABBCC"] {
                assert_eq!(count(color), 1, "missing {color}");
            }
        }
    }
}
