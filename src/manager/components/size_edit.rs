use std::ops::RangeInclusive;

const RATIOS: [(&str, f32); 4] = [
    ("16:9", 16.0 / 9.0),
    ("16:10", 16.0 / 10.0),
    ("4:3", 4.0 / 3.0),
    ("21:9", 21.0 / 9.0),
];

/// The listed ratio of a size, or None for any other.
fn listed_ratio(width: u16, height: u16) -> Option<f32> {
    let actual = f32::from(width) / f32::from(height);
    let mut ratios = RATIOS.iter().map(|(_, ratio)| *ratio);
    ratios.find(|ratio| (actual - ratio).abs() < 0.01)
}

/// Edit a size, whose height follows the width while one of the listed ratios is chosen. The
/// choice is remembered under `id_salt`, because it cannot always be told from the size: "Custom"
/// allows any, and the smallest height doesn't fit the smallest width. It holds for the size that
/// was edited here, not for one that comes from elsewhere, such as another profile.
pub(super) fn ui(
    ui: &mut egui::Ui,
    id_salt: impl egui::AsIdSalt,
    width: &mut u16,
    height: &mut u16,
    range: RangeInclusive<u16>,
) -> bool {
    let id = ui.make_persistent_id(id_salt);
    let mut ratio = ui
        .data(|data| data.get_temp::<(Option<f32>, u16, u16)>(id))
        .filter(|(_, edited_width, edited_height)| {
            (*edited_width, *edited_height) == (*width, *height)
        })
        .map_or_else(|| listed_ratio(*width, *height), |(ratio, ..)| ratio);
    let mut changed = false;

    ui.horizontal(|ui| {
        ui.label("Aspect Ratio:");
        let previous = ratio;
        let name = RATIOS.iter().find(|(_, listed)| Some(*listed) == ratio);
        egui::ComboBox::from_id_salt(id)
            .selected_text(name.map_or("Custom", |(name, _)| *name))
            .show_ui(ui, |ui| {
                for (name, listed) in RATIOS {
                    ui.selectable_value(&mut ratio, Some(listed), name);
                }
                ui.selectable_value(&mut ratio, None, "Custom");
            });
        if ratio != previous {
            changed = ratio.is_some();
        }
    });
    ui.add_space(crate::common::constants::manager_ui::ITEM_SPACING / 2.0);

    ui.horizontal(|ui| {
        ui.label("Width:");
        let slider = egui::Slider::new(width, range.clone()).suffix(" px");
        changed |= ui.add(slider).changed();
    });
    if changed && let Some(ratio) = ratio {
        *height = (f32::from(*width) / ratio).round() as u16;
    }
    ui.horizontal(|ui| {
        ui.label("Height:");
        let slider = egui::Slider::new(height, range).suffix(" px");
        changed |= ui.add_enabled(ratio.is_none(), slider).changed();
    });

    ui.data_mut(|data| data.insert_temp(id, (ratio, *width, *height)));

    ui.weak(format!(
        "Preview: {width}×{height} ({:.2}:1 ratio)",
        f32::from(*width) / f32::from(*height)
    ));
    changed
}

#[cfg(test)]
mod tests {
    /// Press and release the pointer at `pos`, and return the size after it.
    fn click(ctx: &egui::Context, size: (u16, u16), pos: egui::Pos2) -> (u16, u16) {
        let (mut width, mut height) = size;
        let mut changed = false;
        for pressed in [true, false] {
            let events = vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ];
            let input = egui::RawInput {
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                changed |= super::ui(ui, "size", &mut width, &mut height, 100..=1200);
            });
            output.textures_delta.clear();
        }
        assert_eq!(changed, (width, height) != size);
        (width, height)
    }

    /// Click through the sliders from the bottom up, and return each new size.
    fn sizes_from_sliders(size: (u16, u16)) -> Vec<(u16, u16)> {
        let ctx = egui::Context::default();
        let mut sizes = vec![size];
        // The box with the ratios is on top; its popup would cover the sliders.
        for y in (30..200).rev().step_by(4) {
            let size = click(&ctx, sizes[sizes.len() - 1], egui::pos2(110.0, y as f32));
            sizes.push(size);
        }
        sizes.dedup();
        sizes
    }

    #[test]
    fn the_height_follows_the_width_at_a_listed_ratio() {
        // 250x140 is the default size.
        for size in [(250, 140), (400, 225)] {
            let sizes = sizes_from_sliders(size);
            assert_eq!(sizes.len(), 2, "{sizes:?}");
            let (width, height) = sizes[1];
            assert_ne!(width, size.0);
            assert_eq!(height, (f32::from(width) * 9.0 / 16.0).round() as u16);
        }
    }

    /// Focus the number of the width, and type another one digit by digit.
    #[test]
    fn the_height_follows_a_typed_width() {
        let ctx = egui::Context::default();
        let (mut width, mut height) = (250, 140);
        let mut press = |key, text: Option<&str>| {
            let mut events = vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }];
            events.extend(text.map(|text| egui::Event::Text(text.to_string())));
            let input = egui::RawInput {
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                super::ui(ui, "size", &mut width, &mut height, 25..=2000);
            });
            output.textures_delta.clear();
            (width, height)
        };
        // The box with the ratios, the slider and then its number.
        for _ in 0..3 {
            press(egui::Key::Tab, None);
        }
        press(egui::Key::Num3, Some("3"));
        press(egui::Key::Num0, Some("0"));
        press(egui::Key::Num0, Some("0"));
        assert_eq!(press(egui::Key::Enter, None), (300, 169));
        assert_eq!(press(egui::Key::F1, None), (300, 169));
    }

    #[test]
    fn both_sides_of_any_other_size_can_be_set() {
        let sizes = sizes_from_sliders((900, 850));
        assert_eq!(sizes.len(), 3, "{sizes:?}");
        assert_eq!(sizes[1].0, 900);
        assert_ne!(sizes[1].1, 850);
        assert_eq!(sizes[2].1, sizes[1].1);
        assert_ne!(sizes[2].0, 900);
    }
}
