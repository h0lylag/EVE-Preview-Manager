//! Decides when the Manager window hides in the tray and comes back.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use crate::config::profile::HideInTray;

/// How long the tray may be gone before a window hidden in it is shown. Restarting the desktop's
/// panel takes the tray away for a moment only.
const LOST_TRAY_GRACE: Duration = Duration::from_secs(5);

/// The Manager window state owned by the application.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WindowState {
    Shown,
    HiddenToTray,
    /// Asked to appear. It can only be brought to the front once it has.
    Appearing {
        focus: bool,
    },
    /// Asked to come to the front, or shown again. The window manager may still report it as
    /// minimized, which must not hide it.
    Restoring,
}

/// How the Manager window should behave during startup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StartupMode {
    Show,
    HideWhenTrayReady,
}

/// What to do with the Manager window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WindowAction {
    HideToTray,
    Show,
    /// Bring the window to the front, also from the taskbar.
    Activate,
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
    pub(crate) hide_in_tray: HideInTray,
    pub(crate) start_hidden_enabled: bool,
    pub(crate) tray_ready: bool,
    pub(crate) is_minimized: bool,
    pub(crate) is_mapped: bool,
    /// The window's close button was used, not the tray's Quit.
    pub(crate) close_requested: bool,
    pub(crate) now: Instant,
}

impl WindowConditions {
    /// Whether closing the window keeps EPM running. True also for a second click on the close
    /// button that arrives when the window is hidden already.
    pub(crate) fn closes_to_tray(&self) -> bool {
        self.close_requested && self.hide_in_tray.when_closed() && self.tray_ready
    }
}

/// Tracks where the Manager window is.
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
    pub(crate) fn update(&mut self, conditions: WindowConditions) -> Option<WindowAction> {
        if conditions.closes_to_tray() {
            self.window_used();
            return self.hide();
        }

        if self.show_signal.take() {
            self.window_used();
            if self.state == WindowState::HiddenToTray {
                self.state = WindowState::Appearing { focus: true };
                return Some(WindowAction::Show);
            }
            self.state = WindowState::Restoring;
            return Some(WindowAction::Activate);
        }

        match self.state {
            WindowState::Appearing { focus } => {
                if !conditions.is_mapped {
                    return None;
                }
                self.state = WindowState::Restoring;
                return focus.then_some(WindowAction::Activate);
            }
            WindowState::Restoring => {
                if !conditions.is_minimized {
                    self.state = WindowState::Shown;
                }
                return None;
            }
            WindowState::Shown | WindowState::HiddenToTray => {}
        }

        if conditions.hide_in_tray == HideInTray::Never || !conditions.start_hidden_enabled {
            self.startup_mode = StartupMode::Show;
        }

        if !conditions.tray_ready {
            if self.state == WindowState::HiddenToTray {
                let lost_at = *self.tray_lost_at.get_or_insert(conditions.now);
                if conditions.now.duration_since(lost_at) >= LOST_TRAY_GRACE {
                    tracing::warn!("The system tray is gone; showing the window hidden in it");
                    self.tray_lost_at = None;
                    self.shown_for_lost_tray = true;
                    // Nobody asked for the window, so it must not take the focus.
                    self.state = WindowState::Appearing { focus: false };
                    return Some(WindowAction::Show);
                }
            }
            return None;
        }
        self.tray_lost_at = None;

        // GNOME takes the tray away while the screen is locked. Unlocking should not leave the
        // window open.
        let hide_again = std::mem::take(&mut self.shown_for_lost_tray)
            && conditions.hide_in_tray != HideInTray::Never;
        let start_hidden = self.startup_mode == StartupMode::HideWhenTrayReady;
        self.startup_mode = StartupMode::Show;
        let minimized = conditions.is_minimized && conditions.hide_in_tray.when_minimized();
        if hide_again || start_hidden || minimized {
            return self.hide();
        }
        None
    }

    fn hide(&mut self) -> Option<WindowAction> {
        let hidden = self.state == WindowState::HiddenToTray;
        self.state = WindowState::HiddenToTray;
        (!hidden).then_some(WindowAction::HideToTray)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use WindowAction::{Activate, HideToTray, Show};

    fn minimized() -> WindowConditions {
        WindowConditions {
            hide_in_tray: HideInTray::WhenMinimized,
            start_hidden_enabled: false,
            tray_ready: true,
            is_minimized: true,
            is_mapped: false,
            close_requested: false,
            now: Instant::now(),
        }
    }

    fn open() -> WindowConditions {
        WindowConditions {
            is_minimized: false,
            is_mapped: true,
            ..minimized()
        }
    }

    fn shown() -> WindowLifecycle {
        WindowLifecycle::new(StartupMode::Show)
    }

    /// Hides a window in the tray, then returns what each step, in seconds since then, asks for.
    fn after_hiding(
        lifecycle: &mut WindowLifecycle,
        steps: &[(u64, bool)],
    ) -> Vec<Option<WindowAction>> {
        let start = minimized();
        assert_eq!(lifecycle.update(start), Some(HideToTray));
        let steps = steps.iter().map(|&(seconds, tray_ready)| {
            lifecycle.update(WindowConditions {
                tray_ready,
                now: start.now + Duration::from_secs(seconds),
                ..open()
            })
        });
        steps.collect()
    }

    #[test]
    fn a_window_hidden_in_a_lost_tray_is_shown_until_the_tray_returns() {
        let steps = [
            (10, false),
            (14, false),
            (15, false),
            (16, false),
            (17, false),
            (60, false),
            (61, true),
            (62, true),
        ];
        assert_eq!(
            after_hiding(&mut shown(), &steps),
            [
                None,
                None,
                Some(Show),
                None,
                None,
                None,
                Some(HideToTray),
                None
            ]
        );
    }

    #[test]
    fn a_window_used_after_the_tray_was_lost_stays_when_it_returns() {
        let mut lifecycle = shown();
        let steps = [(0, false), (5, false), (6, false), (7, false)];
        assert_eq!(after_hiding(&mut lifecycle, &steps)[1], Some(Show));
        lifecycle.window_used();

        assert_eq!(lifecycle.update(open()), None);
        // Minimizing hides it as before.
        assert_eq!(lifecycle.update(minimized()), Some(HideToTray));
    }

    #[test]
    fn a_window_used_before_a_late_tray_appears_is_not_hidden_by_the_startup_setting() {
        for used in [false, true] {
            let mut lifecycle = WindowLifecycle::new(StartupMode::HideWhenTrayReady);
            let mut conditions = WindowConditions {
                start_hidden_enabled: true,
                tray_ready: false,
                ..open()
            };
            assert_eq!(lifecycle.update(conditions), None);
            if used {
                lifecycle.window_used();
            }
            conditions.tray_ready = true;
            let expected = (!used).then_some(HideToTray);
            assert_eq!(lifecycle.update(conditions), expected);
        }
    }

    #[test]
    fn short_tray_interruptions_do_not_show_the_window() {
        let steps = [(0, false), (4, false), (4, true), (6, false), (10, false)];
        let actions = after_hiding(&mut shown(), &steps);
        assert!(actions.iter().all(Option::is_none), "{actions:?}");
    }

    #[test]
    fn each_setting_hides_the_window_for_its_buttons_only() {
        for (setting, when_minimized, when_closed) in [
            (HideInTray::Never, false, false),
            (HideInTray::WhenClosed, false, true),
            (HideInTray::WhenMinimized, true, false),
            (HideInTray::WhenMinimizedOrClosed, true, true),
        ] {
            for tray_ready in [false, true] {
                let closed = WindowConditions {
                    close_requested: true,
                    ..open()
                };
                for (conditions, hides) in [(minimized(), when_minimized), (closed, when_closed)] {
                    let conditions = WindowConditions {
                        hide_in_tray: setting,
                        tray_ready,
                        ..conditions
                    };
                    let expected = (hides && tray_ready).then_some(HideToTray);
                    assert_eq!(shown().update(conditions), expected, "{conditions:?}");
                }
            }
        }
    }

    #[test]
    fn a_hidden_window_is_hidden_once() {
        let mut lifecycle = shown();
        assert_eq!(lifecycle.update(minimized()), Some(HideToTray));
        assert_eq!(lifecycle.update(minimized()), None);
        let closed_too = WindowConditions {
            hide_in_tray: HideInTray::WhenClosed,
            close_requested: true,
            ..open()
        };
        assert_eq!(lifecycle.update(closed_too), None);
    }

    #[test]
    fn a_hidden_window_comes_to_the_front_once_it_is_on_the_screen() {
        let mut lifecycle = shown();
        for _ in 0..2 {
            assert_eq!(lifecycle.update(minimized()), Some(HideToTray));
            lifecycle.show_signal().request();
            assert_eq!(lifecycle.update(minimized()), Some(Show));
            assert_eq!(lifecycle.update(minimized()), None);
            // It may still count as minimized for a moment, which must not hide it again.
            let stale = WindowConditions {
                is_mapped: true,
                ..minimized()
            };
            assert_eq!(lifecycle.update(stale), Some(Activate));
            assert_eq!(lifecycle.update(stale), None);
            assert_eq!(lifecycle.update(open()), None);
        }
    }

    #[test]
    fn a_window_that_is_not_hidden_comes_to_the_front_at_once() {
        for conditions in [open(), minimized()] {
            let mut lifecycle = shown();
            let conditions = WindowConditions {
                hide_in_tray: HideInTray::Never,
                ..conditions
            };
            lifecycle.show_signal().request();
            assert_eq!(lifecycle.update(conditions), Some(Activate));
            assert_eq!(lifecycle.update(conditions), None);
        }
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
