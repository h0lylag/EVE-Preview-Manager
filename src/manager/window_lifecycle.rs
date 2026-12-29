//! Manager window visibility lifecycle and tray restore signaling.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use eframe::egui;

/// How long the tray may be gone before a window hidden in it is shown. Restarting the desktop's
/// panel takes the tray away for a moment only.
const LOST_TRAY_GRACE: Duration = Duration::from_secs(5);

/// The Manager window state owned by the application.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WindowState {
    Shown,
    HiddenToTray,
    RestoringFromTray,
}

/// How the Manager window should behave during startup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StartupMode {
    Show,
    HideWhenTrayReady,
}

/// A visibility transition requested for the Manager window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WindowAction {
    HideToTray,
    ShowAndFocus,
    /// Nobody asked for the window, so it must not take the focus.
    Show,
}

/// Coalesces show requests sent from the tray thread.
#[derive(Clone, Debug, Default)]
pub(crate) struct ShowWindowSignal {
    requested: Arc<AtomicBool>,
}

impl ShowWindowSignal {
    pub(crate) fn request(&self) {
        self.requested.store(true, Ordering::Relaxed);
    }

    fn take(&self) -> bool {
        self.requested.swap(false, Ordering::Relaxed)
    }
}

/// Current inputs used to reconcile the Manager window lifecycle.
#[derive(Clone, Copy, Debug)]
pub(crate) struct WindowConditions {
    pub(crate) minimize_to_tray_enabled: bool,
    pub(crate) start_hidden_enabled: bool,
    pub(crate) tray_ready: bool,
    pub(crate) is_minimized: bool,
    pub(crate) now: Instant,
}

/// Owns Manager window state and emits the required eframe viewport commands.
#[derive(Debug)]
pub(crate) struct WindowLifecycle {
    state: WindowState,
    startup_mode: StartupMode,
    show_signal: ShowWindowSignal,
    /// When the tray was first seen gone while the window was hidden in it.
    tray_lost_at: Option<Instant>,
    /// The window is shown only because the tray went away, and nobody has used it since.
    shown_for_lost_tray: bool,
}

impl WindowLifecycle {
    pub(crate) fn new(startup_mode: StartupMode) -> Self {
        Self {
            state: WindowState::Shown,
            startup_mode,
            show_signal: ShowWindowSignal::default(),
            tray_lost_at: None,
            shown_for_lost_tray: false,
        }
    }

    pub(crate) fn show_signal(&self) -> ShowWindowSignal {
        self.show_signal.clone()
    }

    /// Someone clicked or typed in the window, so it stays when a tray appears or returns.
    pub(crate) fn window_used(&mut self) {
        self.startup_mode = StartupMode::Show;
        self.shown_for_lost_tray = false;
    }

    /// Reconcile external requests, configuration, and native window state.
    pub(crate) fn update(&mut self, ctx: &egui::Context, conditions: WindowConditions) {
        if self.show_signal.take() {
            self.startup_mode = StartupMode::Show;
            self.shown_for_lost_tray = false;
            self.apply(ctx, WindowAction::ShowAndFocus);
            return;
        }

        // Restoring a minimized X11 window is asynchronous. Ignore the stale minimized
        // state until eframe observes the native window as restored, or we could hide it
        // again immediately after a tray click.
        if self.state == WindowState::RestoringFromTray {
            if !conditions.is_minimized {
                self.state = WindowState::Shown;
            }
            return;
        }

        if self.startup_mode == StartupMode::HideWhenTrayReady
            && (!conditions.minimize_to_tray_enabled || !conditions.start_hidden_enabled)
        {
            self.startup_mode = StartupMode::Show;
        }

        if !conditions.tray_ready {
            if self.state == WindowState::HiddenToTray {
                let lost_at = *self.tray_lost_at.get_or_insert(conditions.now);
                if conditions.now.duration_since(lost_at) >= LOST_TRAY_GRACE {
                    tracing::warn!("The system tray is gone; showing the window hidden in it");
                    self.tray_lost_at = None;
                    self.shown_for_lost_tray = true;
                    self.apply(ctx, WindowAction::Show);
                }
            }
            return;
        }
        self.tray_lost_at = None;
        // GNOME takes the tray away while the screen is locked. Unlocking should not leave the
        // window open.
        let hide_again = std::mem::take(&mut self.shown_for_lost_tray);

        if self.startup_mode == StartupMode::HideWhenTrayReady {
            self.startup_mode = StartupMode::Show;
            self.apply(ctx, WindowAction::HideToTray);
            return;
        }

        if conditions.minimize_to_tray_enabled
            && (conditions.is_minimized || hide_again)
            && self.state == WindowState::Shown
        {
            self.apply(ctx, WindowAction::HideToTray);
        }
    }

    fn apply(&mut self, ctx: &egui::Context, action: WindowAction) {
        match action {
            WindowAction::HideToTray => {
                if self.state == WindowState::HiddenToTray {
                    return;
                }

                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                self.state = WindowState::HiddenToTray;
            }
            WindowAction::ShowAndFocus => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                self.state = WindowState::RestoringFromTray;
            }
            WindowAction::Show => {
                // Hiding already ended the minimized state, and doing that on X11 asks for focus.
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                self.state = WindowState::RestoringFromTray;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_update(
        lifecycle: &mut WindowLifecycle,
        conditions: WindowConditions,
    ) -> egui::FullOutput {
        let ctx = egui::Context::default();
        // Test lifecycle commands without egui's automatic window-theme command.
        ctx.options_mut(|options| options.sync_window_theme = false);
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            lifecycle.update(ui.ctx(), conditions);
        });
        // Headless tests have no renderer to consume texture updates.
        output.textures_delta.clear();
        output
    }

    fn root_commands(output: &egui::FullOutput) -> &[egui::ViewportCommand] {
        &output
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .expect("root viewport output should always exist")
            .commands
    }

    fn ready_conditions() -> WindowConditions {
        WindowConditions {
            minimize_to_tray_enabled: true,
            start_hidden_enabled: false,
            tray_ready: true,
            is_minimized: true,
            now: Instant::now(),
        }
    }

    const HIDE: &[egui::ViewportCommand] = &[
        egui::ViewportCommand::Minimized(false),
        egui::ViewportCommand::Visible(false),
    ];
    const SHOW_WITHOUT_FOCUS: &[egui::ViewportCommand] = &[egui::ViewportCommand::Visible(true)];

    /// Hides a window in the tray, then returns what each step, in seconds since then, queues.
    fn after_hiding(
        lifecycle: &mut WindowLifecycle,
        steps: &[(u64, bool)],
    ) -> Vec<Vec<egui::ViewportCommand>> {
        let start = ready_conditions();
        assert_eq!(root_commands(&run_update(lifecycle, start)), HIDE);
        let steps = steps.iter().map(|&(seconds, tray_ready)| {
            let conditions = WindowConditions {
                tray_ready,
                is_minimized: false,
                now: start.now + Duration::from_secs(seconds),
                ..start
            };
            root_commands(&run_update(lifecycle, conditions)).to_vec()
        });
        steps.collect()
    }

    #[test]
    fn a_window_hidden_in_a_lost_tray_is_shown_until_the_tray_returns() {
        let mut lifecycle = WindowLifecycle::new(StartupMode::Show);
        let steps = [
            (10, false),
            (14, false),
            (15, false),
            (16, false),
            (60, false),
            (61, true),
            (62, true),
        ];
        let nothing: &[egui::ViewportCommand] = &[];
        assert_eq!(
            after_hiding(&mut lifecycle, &steps),
            [
                nothing,
                nothing,
                SHOW_WITHOUT_FOCUS,
                nothing,
                nothing,
                HIDE,
                nothing,
            ]
        );
    }

    #[test]
    fn a_window_used_after_the_tray_was_lost_stays_when_it_returns() {
        let mut lifecycle = WindowLifecycle::new(StartupMode::Show);
        let shown = after_hiding(&mut lifecycle, &[(0, false), (5, false), (6, false)]);
        assert_eq!(shown[1], SHOW_WITHOUT_FOCUS);
        lifecycle.window_used();

        let returned = WindowConditions {
            is_minimized: false,
            ..ready_conditions()
        };
        assert!(root_commands(&run_update(&mut lifecycle, returned)).is_empty());
        // Minimizing hides it as before.
        assert_eq!(
            root_commands(&run_update(&mut lifecycle, ready_conditions())),
            HIDE
        );
    }

    #[test]
    fn a_window_used_before_a_late_tray_appears_is_not_hidden_by_the_startup_setting() {
        let mut lifecycle = WindowLifecycle::new(StartupMode::HideWhenTrayReady);
        let mut conditions = WindowConditions {
            start_hidden_enabled: true,
            tray_ready: false,
            is_minimized: false,
            ..ready_conditions()
        };
        assert!(root_commands(&run_update(&mut lifecycle, conditions)).is_empty());
        lifecycle.window_used();
        conditions.tray_ready = true;
        assert!(root_commands(&run_update(&mut lifecycle, conditions)).is_empty());
    }

    #[test]
    fn short_tray_interruptions_do_not_show_the_window() {
        let mut lifecycle = WindowLifecycle::new(StartupMode::Show);
        let steps = [(0, false), (4, false), (4, true), (6, false), (10, false)];
        let queued = after_hiding(&mut lifecycle, &steps);
        assert!(queued.iter().all(Vec::is_empty), "{queued:?}");
    }

    #[test]
    fn hide_queues_ordered_commands_and_updates_state() {
        let mut lifecycle = WindowLifecycle::new(StartupMode::Show);

        let output = run_update(&mut lifecycle, ready_conditions());

        assert_eq!(
            root_commands(&output),
            &[
                egui::ViewportCommand::Minimized(false),
                egui::ViewportCommand::Visible(false),
            ]
        );
        assert_eq!(lifecycle.state, WindowState::HiddenToTray);
    }

    #[test]
    fn duplicate_hide_is_a_noop() {
        let mut lifecycle = WindowLifecycle::new(StartupMode::Show);
        let conditions = ready_conditions();
        let _ = run_update(&mut lifecycle, conditions);

        let output = run_update(&mut lifecycle, conditions);

        assert!(root_commands(&output).is_empty());
        assert_eq!(lifecycle.state, WindowState::HiddenToTray);
    }

    #[test]
    fn show_queues_restore_commands_and_updates_state() {
        let mut lifecycle = WindowLifecycle::new(StartupMode::Show);
        let _ = run_update(&mut lifecycle, ready_conditions());
        lifecycle.show_signal.request();

        let output = run_update(&mut lifecycle, ready_conditions());

        assert_eq!(
            root_commands(&output),
            &[
                egui::ViewportCommand::Minimized(false),
                egui::ViewportCommand::Visible(true),
                egui::ViewportCommand::Focus,
            ]
        );
        assert_eq!(lifecycle.state, WindowState::RestoringFromTray);
    }

    #[test]
    fn show_while_shown_still_requests_focus() {
        let mut lifecycle = WindowLifecycle::new(StartupMode::Show);
        lifecycle.show_signal.request();

        let output = run_update(
            &mut lifecycle,
            WindowConditions {
                is_minimized: false,
                ..ready_conditions()
            },
        );

        assert!(root_commands(&output).contains(&egui::ViewportCommand::Focus));
        assert_eq!(lifecycle.state, WindowState::RestoringFromTray);
    }

    #[test]
    fn restore_waits_for_native_unminimize_before_accepting_another_hide() {
        let mut lifecycle = WindowLifecycle::new(StartupMode::Show);
        let _ = run_update(&mut lifecycle, ready_conditions());
        lifecycle.show_signal.request();

        let show_output = run_update(&mut lifecycle, ready_conditions());
        assert_eq!(
            root_commands(&show_output),
            &[
                egui::ViewportCommand::Minimized(false),
                egui::ViewportCommand::Visible(true),
                egui::ViewportCommand::Focus,
            ]
        );
        assert_eq!(lifecycle.state, WindowState::RestoringFromTray);

        let stale_minimized_output = run_update(&mut lifecycle, ready_conditions());
        assert!(root_commands(&stale_minimized_output).is_empty());
        assert_eq!(lifecycle.state, WindowState::RestoringFromTray);

        let restored_output = run_update(
            &mut lifecycle,
            WindowConditions {
                is_minimized: false,
                ..ready_conditions()
            },
        );
        assert!(root_commands(&restored_output).is_empty());
        assert_eq!(lifecycle.state, WindowState::Shown);

        let future_hide_output = run_update(&mut lifecycle, ready_conditions());
        assert_eq!(
            root_commands(&future_hide_output),
            &[
                egui::ViewportCommand::Minimized(false),
                egui::ViewportCommand::Visible(false),
            ]
        );
        assert_eq!(lifecycle.state, WindowState::HiddenToTray);
    }

    #[test]
    fn repeated_show_requests_are_coalesced() {
        let signal = ShowWindowSignal::default();
        signal.request();
        signal.request();

        assert!(signal.take());
        assert!(!signal.take());
    }
}
