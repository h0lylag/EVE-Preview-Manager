use super::CharactersState;
use crate::common::constants::manager_ui::*;
use crate::config::profile::{CycleSlot, Profile};
use eframe::egui;
use std::collections::HashMap;

fn slot_label(slot: &CycleSlot) -> String {
    match slot {
        CycleSlot::Eve(name) => name.clone(),
        CycleSlot::Source(name) => format!("[Source] {}", name),
    }
}

/// The choices in the order the window lists them.
fn listed_slots(selections: &HashMap<CycleSlot, bool>) -> Vec<CycleSlot> {
    let mut slots: Vec<CycleSlot> = selections.keys().cloned().collect();
    slots.sort_by_key(slot_label);
    slots
}

/// Append the selected slots that `cycle_list` lacks, in listed order. Returns whether any
/// were added.
fn add_selected(cycle_list: &mut Vec<CycleSlot>, selections: &HashMap<CycleSlot, bool>) -> bool {
    let before = cycle_list.len();
    for slot in listed_slots(selections) {
        if selections[&slot] && !cycle_list.contains(&slot) {
            cycle_list.push(slot);
        }
    }
    cycle_list.len() > before
}

pub fn render_add_characters_modal(
    ctx: &egui::Context,
    profile: &mut Profile,
    state: &mut CharactersState,
    changed: &mut bool,
) {
    let mut open = true;
    egui::Window::new("Add Sources to Cycle Group")
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
        .show(ctx, |ui| {
            ui.set_min_width(300.0);
            ui.label("Select sources to add to cycle order:");
            ui.add_space(ITEM_SPACING / 2.0);

            // Select All / Deselect All toggle
            ui.horizontal(|ui| {
                let all_selected = state.character_selections.values().all(|&v| v);
                let any_selected = state.character_selections.values().any(|&v| v);

                if ui
                    .button(if all_selected {
                        "Deselect All"
                    } else {
                        "Select All"
                    })
                    .clicked()
                {
                    let new_state = !all_selected;
                    for selected in state.character_selections.values_mut() {
                        *selected = new_state;
                    }
                }

                if any_selected {
                    ui.label(format!(
                        "({} selected)",
                        state.character_selections.values().filter(|&&v| v).count()
                    ));
                }
            });

            ui.add_space(ITEM_SPACING / 2.0);
            ui.separator();
            ui.add_space(ITEM_SPACING / 2.0);

            egui::ScrollArea::vertical()
                .max_height(300.0)
                .show(ui, |ui| {
                    for slot in listed_slots(&state.character_selections) {
                        if let Some(selected) = state.character_selections.get_mut(&slot) {
                            // Show if already in cycle group
                            let current_group =
                                &profile.cycle_groups[state.selected_cycle_group_index];

                            let already_in_cycle = current_group.cycle_list.contains(&slot);
                            let display_name = slot_label(&slot);

                            let label_text = if already_in_cycle {
                                format!("{} (already in this group)", display_name)
                            } else {
                                display_name
                            };

                            ui.checkbox(selected, label_text);
                        }
                    }
                });

            ui.add_space(ITEM_SPACING);
            ui.separator();

            ui.horizontal(|ui| {
                if ui.button("Add Selected").clicked() {
                    let current_group = &mut profile.cycle_groups[state.selected_cycle_group_index];
                    *changed |=
                        add_selected(&mut current_group.cycle_list, &state.character_selections);
                    state.show_add_characters_popup = false;
                }

                if ui.button("Cancel").clicked() {
                    state.show_add_characters_popup = false;
                }
            });
        });

    if !open {
        state.show_add_characters_popup = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selected_sources_are_appended_in_the_order_they_are_listed() {
        let eve = |name: &str| CycleSlot::Eve(name.into());
        let source = |name: &str| CycleSlot::Source(name.into());
        let existing = vec![eve("Zoe"), source("Alice")];
        let choices = [
            (eve("Dave"), true),
            (source("Browser"), true),
            (eve("Zoe"), true),
            (eve("Alice"), true),
            (source("Alice"), true),
            (eve("Carol"), false),
            (eve("Bob"), true),
            (source("Dave"), true),
        ];

        for rotation in 0..choices.len() {
            let mut order = choices.clone();
            order.rotate_left(rotation);
            let selections = HashMap::from(order);
            let mut cycle_list = existing.clone();

            assert!(add_selected(&mut cycle_list, &selections));
            assert_eq!(
                cycle_list,
                [
                    existing.clone(),
                    vec![
                        eve("Alice"),
                        eve("Bob"),
                        eve("Dave"),
                        source("Browser"),
                        source("Dave"),
                    ],
                ]
                .concat()
            );
            assert!(!add_selected(&mut cycle_list, &selections));
        }
    }
}
