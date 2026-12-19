use crate::common::color::HexColor;

/// Keep unfinished input editable until a color is picked or middle-click pasted.
pub(super) fn ui(ui: &mut egui::Ui, value: &mut String) -> bool {
    let field = ui
        .add(egui::TextEdit::singleline(value).desired_width(100.0))
        .on_hover_text("#RRGGBB or #AARRGGBB (alpha first)");
    let mut changed = field.changed();

    // egui inserts the PRIMARY selection at the click even if the field was selected.
    // Treat a complete color as a replacement before syncing the picker. Selections often
    // carry surrounding whitespace, such as the newline a triple-click picks up.
    if changed && field.contains_pointer() {
        ui.input(|input| {
            for event in &input.events {
                if let egui::Event::MiddleClickPaste { text, .. } = event
                    && HexColor::parse(text.trim()).is_some()
                {
                    text.trim().clone_into(value);
                    break;
                }
            }
        });
    }

    let id = ui.next_auto_id().with("color_state");
    // Keep hue for gray colors between frames; resync when the backing text changes.
    let mut hsva = ui
        .data(|data| data.get_temp::<(String, egui::ecolor::Hsva)>(id))
        .filter(|(previous, _)| previous == value)
        .map(|(_, hsva)| hsva)
        .unwrap_or_else(|| {
            // The fallback belongs only to the picker; malformed text stays editable.
            let [alpha, red, green, blue] = HexColor::parse(value)
                .map(|color| color.argb32().to_be_bytes())
                .unwrap_or([255; 4]);
            // Convert RGB separately: premultiplied adapters discard it at zero alpha.
            let mut hsva = egui::ecolor::Hsva::from_srgb([red, green, blue]);
            hsva.a = f32::from(alpha) / 255.0;
            hsva
        });
    if egui::color_picker::color_edit_button_hsva(
        ui,
        &mut hsva,
        egui::color_picker::Alpha::OnlyBlend,
    )
    .changed()
    {
        let [red, green, blue, alpha] = hsva.to_srgba_unmultiplied();
        *value = if alpha == 255 {
            format!("#{red:02X}{green:02X}{blue:02X}")
        } else {
            format!("#{alpha:02X}{red:02X}{green:02X}{blue:02X}")
        };
        changed = true;
    }
    ui.data_mut(|data| data.insert_temp(id, (value.clone(), hsva)));
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(
        ctx: &egui::Context,
        value: &mut String,
        events: Vec<egui::Event>,
    ) -> (egui::FullOutput, egui::Rect, bool) {
        let mut rect = egui::Rect::NOTHING;
        let mut changed = false;
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 800.0),
                )),
                events,
                ..Default::default()
            },
            |ui| {
                rect = ui
                    .horizontal(|ui| changed |= super::ui(ui, value))
                    .response
                    .rect;
            },
        );
        output.textures_delta.clear();
        (output, rect, changed)
    }

    fn click(ctx: &egui::Context, value: &mut String, pos: egui::Pos2) -> bool {
        let mut changed = false;
        for pressed in [true, false] {
            changed |= frame(
                ctx,
                value,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            )
            .2;
        }
        changed
    }

    fn picker_gradients(output: &egui::FullOutput) -> impl Iterator<Item = egui::Rect> {
        output.shapes.iter().filter_map(|shape| {
            let egui::epaint::Shape::Rect(painted) = &shape.shape else {
                return None;
            };
            // Exclude the repeating checkerboard behind the gradients.
            let brush = painted.brush.as_ref()?;
            (painted.rect.width() > 200.0 && brush.uv.width() <= 1.0).then_some(painted.rect)
        })
    }

    fn key(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    #[test]
    fn middle_click_replaces_the_whole_color_with_valid_rgb_or_argb() {
        let ctx = egui::Context::default();
        let mut value = String::from("#0072FF");
        let (_, rect, _) = frame(&ctx, &mut value, vec![]);
        let pos = rect.left_center() + egui::vec2(20.0, 0.0);

        for (pasted, expected) in [
            ("#0072FF", "#0072FF"),
            ("#00aBcDeF", "#00aBcDeF"),
            ("ff8000", "ff8000"),
            ("801234AB", "801234AB"),
            (" #123456\n", "#123456"),
        ] {
            let events = vec![
                egui::Event::PointerMoved(pos),
                egui::Event::MiddleClickPaste {
                    pos,
                    text: pasted.into(),
                },
            ];
            let (_, _, changed) = frame(&ctx, &mut value, events);
            assert_eq!(value, expected);
            assert!(changed);
            assert!(!frame(&ctx, &mut value, vec![]).2);
        }
    }

    #[test]
    fn partial_middle_click_and_keyboard_pastes_still_insert_at_the_cursor() {
        let ctx = egui::Context::default();
        let mut value = String::from("#0072FF");
        let (_, rect, _) = frame(&ctx, &mut value, vec![]);
        let pos = rect.left_center() + egui::vec2(85.0, 0.0);
        frame(
            &ctx,
            &mut value,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::MiddleClickPaste {
                    pos,
                    text: "ab".into(),
                },
            ],
        );
        assert_eq!(value, "#0072FFab");
        frame(&ctx, &mut value, vec![egui::Event::Paste("#123456".into())]);
        assert_eq!(value, "#0072FFab#123456");
    }

    #[test]
    fn setting_numeric_alpha_to_zero_preserves_rgb() {
        let ctx = egui::Context::default();
        let mut value = String::from("#1234AB");
        frame(&ctx, &mut value, vec![]);
        let (_, rect, _) = frame(&ctx, &mut value, vec![]);
        click(
            &ctx,
            &mut value,
            rect.right_center() - egui::vec2(10.0, 0.0),
        );
        let (output, _, _) = frame(&ctx, &mut value, vec![]);
        // Only the numeric alpha field shows 255 for this color.
        let alpha = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::epaint::Shape::Text(text) if text.galley.text() == "255" => {
                    Some(text.visual_bounding_rect().center())
                }
                _ => None,
            })
            .expect("picker must show the numeric alpha field");
        click(&ctx, &mut value, alpha);
        frame(&ctx, &mut value, vec![]);
        frame(
            &ctx,
            &mut value,
            vec![
                key(egui::Key::A, egui::Modifiers::COMMAND),
                egui::Event::Paste("0".into()),
            ],
        );
        frame(
            &ctx,
            &mut value,
            vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
        );
        assert_eq!(value, "#001234AB");
    }

    #[test]
    fn color_picker_opens_without_rewriting_input_and_recovers_invalid_text() {
        for input in [
            "",
            "#",
            "#FF",
            "#GG0000",
            "#€ABC",
            "#00FF0000",
            "#0000FF00",
            "#000000FF",
            "#801234AB",
            "#ff0000",
            "#FFFFFF",
        ] {
            let ctx = egui::Context::default();
            let mut value = input.to_owned();
            for _ in 0..2 {
                assert!(!frame(&ctx, &mut value, vec![]).2);
                assert_eq!(value, input);
            }
            let (_, rect, _) = frame(&ctx, &mut value, vec![]);
            assert!(!click(
                &ctx,
                &mut value,
                rect.right_center() - egui::vec2(10.0, 0.0)
            ));
            assert!(egui::Popup::is_any_open(&ctx), "{input:?}");
            assert_eq!(value, input, "opening the picker must preserve exact text");

            if input == "#FFFFFF" {
                // Changing hue while white must survive until saturation changes.
                let (output, _, _) = frame(&ctx, &mut value, vec![]);
                let hue = picker_gradients(&output)
                    .filter(|rect| rect.height() < 40.0)
                    .min_by(|a, b| a.top().total_cmp(&b.top()))
                    .expect("open picker must paint its hue slider");
                assert!(click(
                    &ctx,
                    &mut value,
                    hue.left_center() + egui::vec2(hue.width() * 2.0 / 3.0, 0.0)
                ));
                assert_eq!(value, "#FFFFFF");
            }
            if HexColor::parse(input).is_none() || input == "#FFFFFF" {
                let (output, _, _) = frame(&ctx, &mut value, vec![]);
                let square = picker_gradients(&output)
                    .find(|rect| rect.width() == rect.height())
                    .expect("open picker must paint its color square");
                assert!(click(
                    &ctx,
                    &mut value,
                    square.right_top() + egui::vec2(-0.001, 0.001)
                ));
                let [a, r, g, b] = HexColor::parse(&value).unwrap().argb32().to_be_bytes();
                assert_eq!(a, 255);
                if input == "#FFFFFF" {
                    assert_eq!(b, 255);
                    assert!(r <= 1 && g <= 1, "{value}");
                } else {
                    assert_eq!(r, 255);
                    assert!(g <= 1 && b <= 1, "{value}");
                }
            }

            // Alpha edits must preserve straight RGB, including at zero alpha.
            let original = HexColor::parse(&value).unwrap().argb32().to_be_bytes();
            let (output, _, _) = frame(&ctx, &mut value, vec![]);
            let alpha = picker_gradients(&output)
                .filter(|rect| rect.height() < 40.0)
                .max_by(|a, b| a.bottom().total_cmp(&b.bottom()))
                .expect("open picker must paint its alpha slider");
            assert!(click(
                &ctx,
                &mut value,
                alpha.left_center() + egui::vec2(alpha.width() / 4.0, 0.0)
            ));
            let [a, r, g, b] = HexColor::parse(&value).unwrap().argb32().to_be_bytes();
            assert!((63..=64).contains(&a), "{value}");
            for (actual, expected) in [r, g, b].into_iter().zip(original[1..].iter()) {
                assert!(actual.abs_diff(*expected) <= 1, "{input}: {value}");
            }

            egui::Popup::close_all(&ctx);
            frame(&ctx, &mut value, vec![]);
            click(&ctx, &mut value, rect.left_center() + egui::vec2(20.0, 0.0));
            assert!(
                frame(
                    &ctx,
                    &mut value,
                    vec![
                        key(egui::Key::A, egui::Modifiers::COMMAND),
                        egui::Event::Paste("#001234AB".into()),
                    ]
                )
                .2
            );
            assert_eq!(value, "#001234AB");
            assert!(!frame(&ctx, &mut value, vec![]).2);
            assert_eq!(value, "#001234AB");

            // Reopening after a text edit must use the new color, not cached HSV.
            assert!(!click(
                &ctx,
                &mut value,
                rect.right_center() - egui::vec2(10.0, 0.0)
            ));
            frame(&ctx, &mut value, vec![]);
            assert!(click(
                &ctx,
                &mut value,
                alpha.left_center() + egui::vec2(alpha.width() / 4.0, 0.0)
            ));
            assert_eq!(value, "#401234AB");

            // A profile reload can replace the same field while its popup is open.
            value = "#0000FF00".into();
            assert!(!frame(&ctx, &mut value, vec![]).2);
            assert_eq!(value, "#0000FF00");
            assert!(click(
                &ctx,
                &mut value,
                alpha.left_center() + egui::vec2(alpha.width() / 4.0, 0.0)
            ));
            assert_eq!(value, "#4000FF00");
        }
    }
}
