//! Hotkey settings component for profile configuration

use crate::common::constants::manager_ui::*;
use crate::config::HotkeyBackendType;
use crate::config::profile::{PreviewClick, Profile};
use crate::manager::key_capture::{self, CaptureResult, CaptureState};
use eframe::egui;
use std::sync::mpsc::Receiver;

/// Which of a cycle group's two hotkeys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupHotkey {
    Forward,
    Backward,
}

/// Groups and rules are named by index, so removing one must cancel a capture for them.
#[derive(Debug, Clone, PartialEq, Eq)]
enum CaptureTarget {
    ToggleSkip,
    TogglePreviews,
    LoggedOutUnidentifiedForward,
    LoggedOutUnidentifiedBackward,
    Profile,
    Character(String),
    CycleGroup(usize, GroupHotkey),
    CustomRule(usize),
}

/// State for hotkey settings Manager
pub struct HotkeySettingsState {
    // Input device state
    available_devices: Vec<(String, String)>, // (device_id, friendly_name)
    device_load_error: Option<String>,

    // Key capture state
    show_key_capture_dialog: bool,
    capture_target: Option<CaptureTarget>,
    capture_state_rx: Option<Receiver<CaptureState>>,
    capture_result_rx: Option<Receiver<CaptureResult>>,
    cancel_capture_tx: Option<std::sync::mpsc::Sender<()>>,
    current_capture_state: Option<CaptureState>,
    capture_result: Option<CaptureResult>,
    capture_error: Option<String>,
}

impl HotkeySettingsState {
    #[cfg(test)]
    pub(crate) fn pending_capture_for_test(custom_rule: bool) -> (Self, Receiver<()>) {
        let mut state = Self::new();
        let (cancel_tx, cancel_rx) = std::sync::mpsc::channel();
        state.cancel_capture_tx = Some(cancel_tx);
        state.show_key_capture_dialog = true;
        state.capture_target = Some(if custom_rule {
            CaptureTarget::CustomRule(0)
        } else {
            CaptureTarget::CycleGroup(0, GroupHotkey::Forward)
        });
        // Model a completed capture awaiting Accept, without grabbing desktop input.
        state.capture_result = Some(CaptureResult::Captured(crate::config::HotkeyBinding::new(
            59, false, false, false, false,
        )));
        (state, cancel_rx)
    }

    pub fn new() -> Self {
        // Load available input devices at Manager startup
        let (available_devices, device_load_error) = match crate::daemon::list_input_devices() {
            Ok(devices) => (devices, None),
            Err(e) => {
                tracing::warn!(error = ?e, "Failed to load input device list");
                (Vec::new(), Some(e.to_string()))
            }
        };

        Self {
            available_devices,
            device_load_error,
            show_key_capture_dialog: false,
            capture_target: None,
            capture_state_rx: None,
            capture_result_rx: None,
            cancel_capture_tx: None,
            current_capture_state: None,
            capture_result: None,
            capture_error: None,
        }
    }

    /// Start capturing a key for the specified target.
    /// Spawns a background thread via `key_capture` to listen for raw input events.
    fn start_key_capture(
        &mut self,
        target: CaptureTarget,
        backend: crate::config::HotkeyBackendType,
    ) {
        // Ensure any previous capture is cancelled first
        self.cancel_capture();

        match key_capture::start_capture(backend) {
            Ok((state_rx, result_rx, cancel_tx)) => {
                self.show_key_capture_dialog = true;
                self.capture_target = Some(target);
                self.capture_state_rx = Some(state_rx);
                self.capture_result_rx = Some(result_rx);
                self.cancel_capture_tx = Some(cancel_tx);
                self.current_capture_state = Some(CaptureState::new());
                self.capture_result = None;
                self.capture_error = None;
            }
            Err(e) => {
                self.capture_error = Some(format!("Failed to start key capture: {}", e));
            }
        }
    }

    /// Cancel ongoing key capture
    pub(crate) fn cancel_capture(&mut self) {
        if let Some(tx) = self.cancel_capture_tx.take() {
            let _ = tx.send(());
        }
        self.show_key_capture_dialog = false;
        self.capture_target = None;
        self.capture_state_rx = None;
        self.capture_result_rx = None;
        self.current_capture_state = None;
        self.capture_result = None;
        self.capture_error = None;
    }

    /// Public method for starting EVE character-specific hotkey capture.
    pub fn start_key_capture_for_character(
        &mut self,
        character_name: String,
        backend: crate::config::HotkeyBackendType,
    ) {
        self.start_key_capture(CaptureTarget::Character(character_name), backend);
    }

    pub fn start_key_capture_for_group(
        &mut self,
        group_idx: usize,
        hotkey: GroupHotkey,
        backend: crate::config::HotkeyBackendType,
    ) {
        self.start_key_capture(CaptureTarget::CycleGroup(group_idx, hotkey), backend);
    }

    /// Public method for starting custom rule hotkey capture
    pub fn start_key_capture_for_custom_rule(
        &mut self,
        rule_idx: usize,
        backend: crate::config::HotkeyBackendType,
    ) {
        self.start_key_capture(CaptureTarget::CustomRule(rule_idx), backend);
    }

    pub fn is_capturing_for(&self, character_name: &str) -> bool {
        if let Some(CaptureTarget::Character(ref target)) = self.capture_target {
            target == character_name && self.show_key_capture_dialog
        } else {
            false
        }
    }

    pub fn is_capturing_for_group(&self, group_idx: usize, hotkey: GroupHotkey) -> bool {
        self.show_key_capture_dialog
            && self.capture_target == Some(CaptureTarget::CycleGroup(group_idx, hotkey))
    }

    pub fn is_capturing_custom_rule(&self, rule_idx: usize) -> bool {
        if let Some(CaptureTarget::CustomRule(target)) = &self.capture_target {
            *target == rule_idx && self.show_key_capture_dialog
        } else {
            false
        }
    }

    /// Check if the key capture dialog is currently open
    pub fn is_dialog_open(&self) -> bool {
        self.show_key_capture_dialog
    }
}

impl Default for HotkeySettingsState {
    fn default() -> Self {
        Self::new()
    }
}

/// Renders hotkey settings UI and returns true if changes were made
pub fn ui(ui: &mut egui::Ui, profile: &mut Profile, state: &mut HotkeySettingsState) -> bool {
    let mut changed = false;

    // Poll capture state updates if capture is active.
    // logic moved to render_key_capture_modal

    // Show capture error if any
    if let Some(ref error) = state.capture_error {
        ui.colored_label(egui::Color32::from_rgb(200, 0, 0), format!("⚠ {}", error));
        ui.add_space(ITEM_SPACING);
    }

    ui.columns(2, |columns| {
        // --- Column 1: General & Cycle Settings ---
        columns[0].group(|ui| {
            ui.set_min_width(ui.available_width());
            ui.label(egui::RichText::new("General Settings").strong());
            ui.add_space(ITEM_SPACING);

            // Backend selector
            ui.label("Hotkey Backend:");
            ui.add_space(ITEM_SPACING / 2.0);

            use crate::config::HotkeyBackendType;
            let backend_display = match profile.hotkey_backend {
                HotkeyBackendType::X11 => "X11 (Recommended)",
                HotkeyBackendType::Evdev => "evdev (Advanced - Requires Permissions)",
            };

            egui::ComboBox::from_id_salt("hotkey_backend_selector")
                .selected_text(backend_display)
                .width(ui.available_width())
                .show_ui(ui, |ui| {
                    if ui.selectable_value(&mut profile.hotkey_backend, HotkeyBackendType::X11, "X11 (Recommended)").clicked() {
                        changed = true;
                    }
                    if ui.selectable_value(&mut profile.hotkey_backend, HotkeyBackendType::Evdev, "evdev (Advanced - Requires Permissions)").clicked() {
                        changed = true;
                    }
                });

            ui.add_space(ITEM_SPACING / 4.0);

            // Show backend capabilities and warnings
            match profile.hotkey_backend {
                HotkeyBackendType::X11 => {
                    // No extra info needed for X11
                }
                HotkeyBackendType::Evdev => {
                    ui.label(egui::RichText::new("⚠ Security Warning: evdev backend requires 'input' group membership.").small());
                }
            }

            ui.add_space(ITEM_SPACING);
            ui.separator();
            ui.add_space(ITEM_SPACING);

            // Input device selector (only shown for evdev backend)
            if profile.hotkey_backend == HotkeyBackendType::Evdev {
                ui.label("Input device to monitor:");
                ui.add_space(ITEM_SPACING / 2.0);

                let selected_display = match profile.hotkey_input_device.as_deref() {
                    None => "---".to_string(),
                    Some("auto") => "Auto-Detect (Recommended)".to_string(),
                    Some("all") => "All Devices".to_string(),
                    Some(device_id) => {
                        state.available_devices.iter()
                            .find(|(id, _)| id == device_id)
                            .map(|(_, name)| name.clone())
                            .unwrap_or_else(|| "Auto-Detect (Recommended)".to_string())
                    }
                };

                egui::ComboBox::from_id_salt("hotkey_device_selector")
                    .selected_text(&selected_display)
                    .width(ui.available_width())
                    .show_ui(ui, |ui| {
                        if ui.selectable_value(&mut profile.hotkey_input_device, None, "---").clicked() {
                            changed = true;
                        }
                        if ui.selectable_value(&mut profile.hotkey_input_device, Some("auto".to_string()), "Auto-Detect (Recommended)").clicked() {
                            changed = true;
                        }
                        if ui.selectable_value(&mut profile.hotkey_input_device, Some("all".to_string()), "All Devices").clicked() {
                            changed = true;
                        }
                    });

                if let Some(ref error) = state.device_load_error {
                    ui.add_space(ITEM_SPACING / 4.0);
                    ui.label(egui::RichText::new(format!("⚠ {}", error)).small().color(egui::Color32::from_rgb(200, 100, 0)));
                }

                // Show helper text for auto-detect mode
                if profile.hotkey_input_device.as_deref() == Some("auto") {
                    ui.add_space(ITEM_SPACING / 4.0);
                    ui.label(egui::RichText::new("Devices will be automatically detected when you bind keys").small().weak());
                }

                // Show helper text for all devices mode
                if profile.hotkey_input_device.as_deref() == Some("all") {
                    ui.add_space(ITEM_SPACING / 4.0);
                    ui.label(egui::RichText::new("Hotkeys will work from any connected input device").small().weak());
                }

                 ui.add_space(ITEM_SPACING);
                 ui.separator();
                 ui.add_space(ITEM_SPACING);
            }

            // For X11 backend, device selection is not applicable
            let device_selected = match profile.hotkey_backend {
                HotkeyBackendType::X11 => true, // Always enabled for X11
                HotkeyBackendType::Evdev => profile.hotkey_input_device.is_some(),
            };

            ui.add_enabled_ui(device_selected, |ui| {
                // Require tracked source focus checkbox
                if ui.checkbox(&mut profile.hotkey_require_eve_focus, "Require source window focus").changed() {
                    changed = true;
                }
                ui.label(egui::RichText::new("Cycle hotkeys only work when an EVE client or custom source is focused").small().weak());
            });
        });

        let device_selected = match profile.hotkey_backend {
            HotkeyBackendType::X11 => true,
            HotkeyBackendType::Evdev => profile.hotkey_input_device.is_some(),
        };

        columns[0].add_space(ITEM_SPACING);
        columns[0].group(|ui| {
            ui.set_min_width(ui.available_width());
            ui.label(egui::RichText::new("Cycle Group Hotkeys").strong());
            ui.add_space(ITEM_SPACING);
            ui.label("Set cycle group hotkeys in the Characters tab.");

            ui.add_enabled_ui(device_selected, |ui| {
                ui.add_space(ITEM_SPACING);
                ui.separator();
                ui.add_space(ITEM_SPACING);

                ui.label("Unidentified Login-Screen Clients:");
                ui.add_space(ITEM_SPACING / 2.0);

                ui.horizontal(|ui| {
                    ui.label("Forward:");
                    let binding_text = profile
                        .hotkey_logged_out_unidentified_cycle_forward
                        .as_ref()
                        .map(|b| b.display_name())
                        .unwrap_or_else(|| "Not set".to_string());

                    let color = if profile
                        .hotkey_logged_out_unidentified_cycle_forward
                        .is_none()
                    {
                        ui.style().visuals.weak_text_color()
                    } else {
                        ui.style().visuals.text_color()
                    };

                    ui.label(egui::RichText::new(binding_text).strong().color(color));

                    if ui.button("⌨ Bind").clicked() {
                        state.start_key_capture(
                            CaptureTarget::LoggedOutUnidentifiedForward,
                            profile.hotkey_backend,
                        );
                    }

                    if profile
                        .hotkey_logged_out_unidentified_cycle_forward
                        .is_some()
                        && ui.small_button("✖").on_hover_text("Clear binding").clicked()
                    {
                        profile.hotkey_logged_out_unidentified_cycle_forward = None;
                        changed = true;
                    }
                });

                ui.horizontal(|ui| {
                    ui.label("Backward:");
                    let binding_text = profile
                        .hotkey_logged_out_unidentified_cycle_backward
                        .as_ref()
                        .map(|b| b.display_name())
                        .unwrap_or_else(|| "Not set".to_string());

                    let color = if profile
                        .hotkey_logged_out_unidentified_cycle_backward
                        .is_none()
                    {
                        ui.style().visuals.weak_text_color()
                    } else {
                        ui.style().visuals.text_color()
                    };

                    ui.label(egui::RichText::new(binding_text).strong().color(color));

                    if ui.button("⌨ Bind").clicked() {
                        state.start_key_capture(
                            CaptureTarget::LoggedOutUnidentifiedBackward,
                            profile.hotkey_backend,
                        );
                    }

                    if profile
                        .hotkey_logged_out_unidentified_cycle_backward
                        .is_some()
                        && ui.small_button("✖").on_hover_text("Clear binding").clicked()
                    {
                        profile.hotkey_logged_out_unidentified_cycle_backward = None;
                        changed = true;
                    }
                });

                ui.add_space(ITEM_SPACING);
                ui.label(egui::RichText::new("Cycle login-screen clients with no remembered character. Available whether or not they are appended to cycle groups.").weak().small());
            });
        });

        // --- Column 2: Other Hotkeys ---
        columns[1].group(|ui| {
            ui.set_min_width(ui.available_width());
            ui.label(egui::RichText::new("Other Hotkeys").strong());
            ui.add_space(ITEM_SPACING);

            ui.add_enabled_ui(device_selected, |ui| {
                 ui.label("Load Profile Hotkey:");
                 ui.add_space(ITEM_SPACING / 2.0);

                 ui.horizontal(|ui| {
                    let binding_text = profile.hotkey_profile_switch.as_ref()
                        .map(|b| b.display_name())
                        .unwrap_or_else(|| "Not set".to_string());

                    let color = if profile.hotkey_profile_switch.is_none() {
                        ui.style().visuals.weak_text_color() // Less critical than cycle keys
                    } else {
                        ui.style().visuals.text_color()
                    };

                    ui.label(egui::RichText::new(binding_text).strong().color(color));

                    if ui.button("⌨ Bind").clicked() {
                        state.start_key_capture(CaptureTarget::Profile, profile.hotkey_backend);
                    }

                     if profile.hotkey_profile_switch.is_some() && ui.small_button("✖").on_hover_text("Clear binding").clicked() {
                        profile.hotkey_profile_switch = None;
                        changed = true;
                    }
                 });

                 ui.add_space(ITEM_SPACING);
                 ui.label(egui::RichText::new("Pressing this hotkey will immediately switch to this profile.").weak().small());

                 ui.add_space(ITEM_SPACING);
                 ui.separator();
                 ui.add_space(ITEM_SPACING);

                 // Toggle Skip: a key for the focused source, a click for any preview
                 ui.label("Toggle Skip:");
                 ui.add_space(ITEM_SPACING / 2.0);

                 ui.horizontal(|ui| {
                    ui.label("Hotkey:");
                    let binding_text = profile.hotkey_toggle_skip.as_ref()
                        .map(|b| b.display_name())
                        .unwrap_or_else(|| "Not set".to_string());

                    // Use default text color if set, weak if not (optional feature)
                    let color = if profile.hotkey_toggle_skip.is_none() {
                         ui.style().visuals.weak_text_color()
                    } else {
                        ui.style().visuals.text_color()
                    };

                    ui.label(egui::RichText::new(binding_text).strong().color(color));

                    if ui.button("⌨ Bind").clicked() {
                        state.start_key_capture(CaptureTarget::ToggleSkip, profile.hotkey_backend);
                    }

                    if profile.hotkey_toggle_skip.is_some() && ui.small_button("✖").on_hover_text("Clear binding").clicked() {
                        profile.hotkey_toggle_skip = None;
                        changed = true;
                    }
                 });
            });

            // Clicks don't come from the evdev device, so they can be set without one.
            ui.horizontal(|ui| {
                ui.label("Click on a preview:");
                let name = |click: Option<PreviewClick>| {
                    click.map_or("Not set", PreviewClick::display_name)
                };
                let previous = profile.click_toggle_skip;
                egui::ComboBox::from_id_salt("toggle_skip_click")
                    .selected_text(name(previous))
                    .show_ui(ui, |ui| {
                        for click in std::iter::once(None).chain(PreviewClick::ALL.map(Some)) {
                            ui.selectable_value(&mut profile.click_toggle_skip, click, name(click));
                        }
                    });
                changed |= profile.click_toggle_skip != previous;
            });
            ui.add_space(ITEM_SPACING);
            ui.label(egui::RichText::new("Temporarily leave a source out of cycling. The hotkey acts on the focused source, the click on the preview you click. Set either or both.").weak().small());

            ui.add_enabled_ui(device_selected, |ui| {
                 ui.add_space(ITEM_SPACING);
                 ui.separator();
                 ui.add_space(ITEM_SPACING);

                 // Toggle Previews Hotkey
                 ui.label("Toggle Previews Hotkey:");
                 ui.add_space(ITEM_SPACING / 2.0);

                 ui.horizontal(|ui| {
                    let binding_text = profile.hotkey_toggle_previews.as_ref()
                        .map(|b| b.display_name())
                        .unwrap_or_else(|| "Not set".to_string());

                    let color = if profile.hotkey_toggle_previews.is_none() {
                         ui.style().visuals.weak_text_color()
                    } else {
                        ui.style().visuals.text_color()
                    };

                    ui.label(egui::RichText::new(binding_text).strong().color(color));

                    if ui.button("⌨ Bind").clicked() {
                        state.start_key_capture(CaptureTarget::TogglePreviews, profile.hotkey_backend);
                    }

                    if profile.hotkey_toggle_previews.is_some() && ui.small_button("✖").on_hover_text("Clear binding").clicked() {
                        profile.hotkey_toggle_previews = None;
                        changed = true;
                    }
                 });
                 ui.add_space(ITEM_SPACING);
                 ui.label(egui::RichText::new("Show/Hide all thumbnails (resets to visible on restart).").weak().small());

                 if profile.hotkey_backend == HotkeyBackendType::Evdev {
                      ui.add_space(ITEM_SPACING);
                      ui.label(egui::RichText::new("Note: Global profile hotkeys require the Evdev backend to work reliably when the EVE client is not focused.").weak().small().italics());
                 }
            });
         });
    });

    // Key Capture Dialog
    if state.show_key_capture_dialog {
        changed |= render_key_capture_modal(ui, profile, state);
    }

    changed
}

/// Renders the key capture modal dialog
/// Returns true if changes were made (e.g. key bound)
pub fn render_key_capture_modal(
    ui: &mut egui::Ui,
    profile: &mut Profile,
    state: &mut HotkeySettingsState,
) -> bool {
    let mut changed = false;

    // Poll capture state updates if capture is active.
    // We use channels to receive async updates from the capture thread without blocking the Manager.
    if state.show_key_capture_dialog {
        // Check for final result first
        let mut got_result = false;
        if let Some(ref result_rx) = state.capture_result_rx
            && let Ok(result) = result_rx.try_recv()
        {
            // Auto-close on Escape (Cancelled)
            if matches!(result, CaptureResult::Cancelled) {
                state.cancel_capture();
                got_result = false;
            } else {
                state.capture_result = Some(result);
                got_result = true;
            }
        }

        // Update state
        if let Some(ref state_rx) = state.capture_state_rx {
            if got_result {
                let mut last_state = None;
                while let Ok(capture_state) = state_rx.try_recv() {
                    last_state = Some(capture_state);
                }
                if let Some(capture_state) = last_state {
                    state.current_capture_state = Some(capture_state);
                }
            } else if let Ok(capture_state) = state_rx.try_recv() {
                state.current_capture_state = Some(capture_state);
            }
        }
    }

    egui::Window::new("⌨ Capture Key")
        .collapsible(false)
        .resizable(false)
        .fixed_size([370.0, 280.0])
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
        .show(ui.ctx(), |ui| {
            let target_name = match state.capture_target {
                Some(CaptureTarget::ToggleSkip) => "Toggle Skip".to_string(),
                Some(CaptureTarget::TogglePreviews) => "Toggle Previews".to_string(),
                Some(CaptureTarget::LoggedOutUnidentifiedForward) => {
                    "Unidentified Login-Screen Client Forward".to_string()
                }
                Some(CaptureTarget::LoggedOutUnidentifiedBackward) => {
                    "Unidentified Login-Screen Client Backward".to_string()
                }
                Some(CaptureTarget::Profile) => "Switch to Profile".to_string(),
                Some(CaptureTarget::Character(ref name)) => format!("Character: {}", name),
                Some(CaptureTarget::CycleGroup(group_idx, hotkey)) => {
                    let group = profile.cycle_groups.get(group_idx);
                    let name = group.map_or("Unknown", |group| group.name.as_str());
                    format!("Cycle Group: {name} ({hotkey:?})")
                }
                Some(CaptureTarget::CustomRule(rule_idx)) => profile
                    .custom_windows
                    .get(rule_idx)
                    .map(|rule| format!("Custom Source: {}", rule.alias))
                    .unwrap_or_else(|| "Custom Source".to_string()),
                None => "Unknown".to_string(),
            };

            ui.label(format!("Binding key for: {}", target_name));
            ui.add_space(ITEM_SPACING);

            // Show current capture state
            if let Some(ref capture_state) = state.current_capture_state {
                ui.group(|ui| {
                    ui.set_min_width(320.0);
                    ui.vertical_centered(|ui| {
                        ui.add_space(ITEM_SPACING);
                        ui.label(
                            egui::RichText::new(&capture_state.description)
                                .size(20.0)
                                .strong(),
                        );
                        ui.add_space(ITEM_SPACING);
                    });
                });
            } else {
                ui.label("Initializing capture...");
            }

            ui.add_space(ITEM_SPACING);

            // Reserve space for device list (shown after capture)
            // This prevents the modal from shifting when devices are displayed
            if let Some(CaptureResult::Captured(binding)) = &state.capture_result {
                if !binding.source_devices.is_empty() {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.label(egui::RichText::new("Detected on:").weak().small());
                    for device_id in &binding.source_devices {
                        // Format device ID to be more readable
                        let friendly_device = device_id
                            .replace("-event-kbd", " (Keyboard)")
                            .replace("-event-mouse", " (Mouse)")
                            .replace("_", " ")
                            .replace("-", " ");
                        ui.label(
                            egui::RichText::new(format!("  • {}", friendly_device))
                                .weak()
                                .small(),
                        );
                    }
                    ui.spacing_mut().item_spacing.y = 4.0;
                } else {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.label("");
                    ui.label("");
                    ui.label("");
                    ui.spacing_mut().item_spacing.y = 4.0;
                }
            } else {
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.label("");
                ui.label("");
                ui.label("");
                ui.spacing_mut().item_spacing.y = 4.0;
            }

            ui.add_space(ITEM_SPACING);

            // Instructions
            ui.label(egui::RichText::new("Instructions:").strong());
            ui.label("• Press any key combination to bind it");
            ui.label("• Press Esc to cancel");

            ui.add_space(ITEM_SPACING);

            // Check if capture completed
            if let Some(ref result) = state.capture_result {
                match result {
                    CaptureResult::Captured(binding) => {
                        let binding_clone = binding.clone();
                        let target = state.capture_target.clone();

                        ui.separator();
                        ui.add_space(ITEM_SPACING / 2.0);

                        let mut should_accept = false;
                        let mut should_retry = false;
                        let mut should_cancel = false;

                        // Check for Escape key to cancel at confirmation step
                        ui.input(|i| {
                            if i.key_pressed(egui::Key::Escape) {
                                should_cancel = true;
                            }
                        });

                        ui.horizontal(|ui| {
                            if ui.button("💾 Accept").clicked() {
                                should_accept = true;
                            }

                            if ui.button("⟲ Try Again").clicked() {
                                should_retry = true;
                            }
                        });

                        if should_cancel {
                            state.cancel_capture();
                        } else if should_accept {
                            match target {
                                Some(CaptureTarget::ToggleSkip) => {
                                    profile.hotkey_toggle_skip = Some(binding_clone);
                                    changed = true;
                                }
                                Some(CaptureTarget::TogglePreviews) => {
                                    profile.hotkey_toggle_previews = Some(binding_clone);
                                    changed = true;
                                }
                                Some(CaptureTarget::LoggedOutUnidentifiedForward) => {
                                    profile.hotkey_logged_out_unidentified_cycle_forward =
                                        Some(binding_clone);
                                    changed = true;
                                }
                                Some(CaptureTarget::LoggedOutUnidentifiedBackward) => {
                                    profile.hotkey_logged_out_unidentified_cycle_backward =
                                        Some(binding_clone);
                                    changed = true;
                                }
                                Some(CaptureTarget::Profile) => {
                                    profile.hotkey_profile_switch = Some(binding_clone);
                                    changed = true;
                                }
                                Some(CaptureTarget::Character(ref char_name)) => {
                                    profile
                                        .character_hotkeys
                                        .insert(char_name.clone(), binding_clone);
                                    changed = true;
                                }
                                Some(CaptureTarget::CycleGroup(group_idx, hotkey)) => {
                                    if let Some(group) = profile.cycle_groups.get_mut(group_idx) {
                                        *match hotkey {
                                            GroupHotkey::Forward => &mut group.hotkey_forward,
                                            GroupHotkey::Backward => &mut group.hotkey_backward,
                                        } = Some(binding_clone);
                                        changed = true;
                                    }
                                }
                                Some(CaptureTarget::CustomRule(rule_idx)) => {
                                    if let Some(rule) = profile.custom_windows.get_mut(rule_idx) {
                                        rule.hotkey = Some(binding_clone);
                                        changed = true;
                                    }
                                }
                                None => {}
                            }
                            state.cancel_capture();
                        }

                        if should_retry && let Some(ref t) = target {
                            state.start_key_capture(t.clone(), profile.hotkey_backend);
                        }
                    }
                    CaptureResult::Cancelled => {
                        // Handled automatically above
                    }
                    CaptureResult::Timeout => {
                        ui.colored_label(
                            egui::Color32::from_rgb(200, 100, 0),
                            "Capture timed out (no key pressed)",
                        );
                        ui.add_space(ITEM_SPACING);
                        if ui.button("Close").clicked() {
                            state.cancel_capture();
                        }
                    }
                    CaptureResult::Error(err) => {
                        ui.colored_label(
                            egui::Color32::from_rgb(200, 0, 0),
                            format!("Error: {}", err),
                        );
                        ui.add_space(ITEM_SPACING);
                        if ui.button("Close").clicked() {
                            state.cancel_capture();
                        }
                    }
                }
            } else {
                ui.separator();
                ui.add_space(ITEM_SPACING / 2.0);
                if ui.button("✖ Cancel").clicked() {
                    state.cancel_capture();
                }
            }
        });

    changed
}
