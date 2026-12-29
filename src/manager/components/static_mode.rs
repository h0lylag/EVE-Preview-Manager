use super::color_edit;
use crate::common::types::PreviewMode;

/// Edit whether a preview is static, and its color. `last_color` keeps the color while the mode
/// is off, so that switching it back on brings the color back.
pub(super) fn ui(
    ui: &mut egui::Ui,
    mode: &mut PreviewMode,
    last_color: &mut Option<String>,
) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.label("Static Mode:");
        let mut is_static = matches!(mode, PreviewMode::Static { .. });
        if ui.checkbox(&mut is_static, "Enabled").changed() {
            let new_mode = if is_static {
                let color = last_color.take();
                PreviewMode::Static {
                    color: color.unwrap_or_else(|| PreviewMode::DEFAULT_STATIC_COLOR.to_string()),
                }
            } else {
                PreviewMode::Live
            };
            if let PreviewMode::Static { color } = std::mem::replace(mode, new_mode) {
                *last_color = Some(color);
            }
            changed = true;
        }
    });

    if let PreviewMode::Static { color } = mode {
        ui.indent("static_mode_details", |ui| {
            ui.horizontal(|ui| {
                ui.label("Color:");
                changed |= color_edit::ui(ui, color);
            });
        });
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switching_static_mode_off_and_on_keeps_the_color() {
        let ctx = egui::Context::default();
        let mut mode = PreviewMode::Live;
        let mut last_color = None;
        // Tab reaches the checkbox first, and Space toggles it.
        let mut press = |key, mode: &mut PreviewMode| {
            let events = [true, false].map(|pressed| egui::Event::Key {
                key,
                physical_key: None,
                pressed,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            });
            let input = egui::RawInput {
                events: events.to_vec(),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                super::ui(ui, mode, &mut last_color);
            });
            output.textures_delta.clear();
        };
        press(egui::Key::Tab, &mut mode);
        press(egui::Key::Tab, &mut mode);
        press(egui::Key::Space, &mut mode);
        let static_mode = |color: &str| PreviewMode::Static {
            color: color.to_string(),
        };
        assert_eq!(mode, static_mode(PreviewMode::DEFAULT_STATIC_COLOR));

        mode = static_mode("#123456");
        press(egui::Key::Space, &mut mode);
        assert_eq!(mode, PreviewMode::Live);
        press(egui::Key::Space, &mut mode);
        assert_eq!(mode, static_mode("#123456"));
    }
}
