use anyhow::{Context, Result};
use ipc_channel::IpcError;
use ipc_channel::ipc::{IpcOneShotServer, IpcSender};
use std::process::{Child, ExitStatus};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use tracing::{debug, error, info, warn};

use crate::common::constants::manager_ui::*;
use crate::common::ipc::{BootstrapMessage, ConfigMessage, DaemonMessage, ThumbnailSpatialUpdate};

use super::core::SaveMode;
use crate::manager::utils::spawn_daemon;

use super::DaemonStatus;
use super::SharedState;

const GRACEFUL_DAEMON_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
const DAEMON_SHUTDOWN_POLL_INTERVAL: Duration = Duration::from_millis(25);
/// The daemon connects once it has set up X11, which normally takes milliseconds.
const DAEMON_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// A launched child that has not connected yet, and the thread waiting for it to.
///
/// Dropping this ends the wait. The thread blocks until something connects, so without that a
/// child that never does would leave behind the thread, its socket and its temporary directory.
pub(super) struct PendingLaunch {
    connected: mpsc::Receiver<BootstrapMessage>,
    endpoint: String,
    started: Instant,
}

impl PendingLaunch {
    fn listen() -> Result<Self> {
        let (server, endpoint) =
            IpcOneShotServer::<BootstrapMessage>::new().context("Failed to create IPC server")?;
        let (tx, connected) = mpsc::channel();
        std::thread::Builder::new()
            .name("daemon-connect".into())
            .spawn(move || match server.accept() {
                Ok((_, channels)) => {
                    info!("Daemon connected via IPC");
                    let _ = tx.send(channels);
                }
                Err(IpcError::Disconnected) => debug!("Launch ended before the daemon connected"),
                Err(error) => error!(%error, "Failed to accept IPC connection"),
            })
            .context("Failed to start the thread that waits for the daemon")?;
        Ok(Self {
            connected,
            endpoint,
            started: Instant::now(),
        })
    }
}

impl Drop for PendingLaunch {
    fn drop(&mut self) {
        // The thread takes one connection and sees this one close without a message. Once a
        // daemon has connected, the endpoint is gone and this fails without effect.
        let _ = IpcSender::<BootstrapMessage>::connect(std::mem::take(&mut self.endpoint));
    }
}

fn wait_for_child_exit(child: &mut Child, timeout: Duration) -> Result<Option<ExitStatus>> {
    let deadline = Instant::now() + timeout;

    loop {
        if let Some(status) = child
            .try_wait()
            .context("Failed to query daemon status while stopping")?
        {
            return Ok(Some(status));
        }

        let now = Instant::now();
        if now >= deadline {
            return Ok(None);
        }

        std::thread::sleep((deadline - now).min(DAEMON_SHUTDOWN_POLL_INTERVAL));
    }
}

impl SharedState {
    fn clear_daemon_ipc_state(&mut self) {
        self.ipc_config_tx = None;
        self.pending_launch = None;
        self.daemon_status_rx = None;
        self.applied_config = None;
        self.ipc_healthy = false;
    }

    pub fn start_daemon(&mut self) -> Result<()> {
        if self.daemon.is_some() {
            return Ok(());
        }

        if let Err(err) = self.validate_config() {
            warn!(error = ?err, "Daemon start blocked by invalid configuration");
            self.daemon_status = DaemonStatus::Stopped;
            self.status_message = Some(super::types::StatusMessage {
                text: format!("Daemon not started: {err:#}"),
                color: STATUS_STOPPED,
            });
            self.config_status_message = Some(super::types::StatusMessage {
                text: "Fix profile, cycle-group, or custom source names before applying"
                    .to_string(),
                color: COLOR_ERROR,
            });
            return Ok(());
        }

        // Listen first, so the child has something to connect to. A failed spawn drops this.
        let launch = PendingLaunch::listen()?;
        let child = spawn_daemon(&launch.endpoint, self.debug_mode)?;
        debug!(pid = child.id(), server_name = %launch.endpoint, "Started daemon process");

        self.pending_launch = Some(launch);
        self.daemon = Some(child);
        self.daemon_status = DaemonStatus::Starting;
        Ok(())
    }

    pub fn stop_daemon(&mut self) -> Result<()> {
        if let Some(mut child) = self.daemon.take() {
            let pid = child.id();
            info!(pid, "Stopping daemon process");

            let config_tx = self.ipc_config_tx.take();
            // Retire the child's channels first: whatever it still reports belongs to settings
            // that are being replaced, even if waiting for it fails below.
            self.clear_daemon_ipc_state();

            let had_ipc_channel = if let Some(tx) = config_tx {
                match tx.send(ConfigMessage::Shutdown) {
                    Ok(()) => {
                        debug!(pid, "Sent graceful shutdown request to daemon");
                    }
                    Err(e) => {
                        warn!(
                            pid,
                            error = %e,
                            "Failed to send graceful shutdown request; waiting for daemon anyway"
                        );
                    }
                }
                true
            } else {
                false
            };

            let status = if had_ipc_channel {
                match wait_for_child_exit(&mut child, GRACEFUL_DAEMON_SHUTDOWN_TIMEOUT)? {
                    Some(status) => status,
                    None => {
                        warn!(
                            pid,
                            timeout_ms = GRACEFUL_DAEMON_SHUTDOWN_TIMEOUT.as_millis(),
                            "Daemon did not exit gracefully in time; sending SIGKILL"
                        );
                        if let Err(e) = child.kill() {
                            error!(pid, error = %e, "Failed to send SIGKILL to daemon");
                        } else {
                            debug!(pid, "SIGKILL sent successfully");
                        }
                        child
                            .wait()
                            .context("Failed to wait for daemon after SIGKILL")?
                    }
                }
            } else {
                warn!(pid, "No daemon IPC channel available; sending SIGKILL");
                if let Err(e) = child.kill() {
                    error!(pid, error = %e, "Failed to send SIGKILL to daemon");
                } else {
                    debug!(pid, "SIGKILL sent successfully");
                }
                child
                    .wait()
                    .context("Failed to wait for daemon after SIGKILL")?
            };

            info!(pid, status = ?status, "Daemon exited");
            self.daemon_status = if status.success() {
                DaemonStatus::Stopped
            } else {
                DaemonStatus::Crashed(status.code())
            };
        }
        Ok(())
    }

    pub fn restart_daemon(&mut self) {
        if let Err(err) = self.validate_config() {
            self.status_message = Some(super::types::StatusMessage {
                text: format!(
                    "Restart blocked: {err:#}. Repair configuration names before retrying."
                ),
                color: COLOR_ERROR,
            });
            return;
        }
        info!("Restart requested");
        self.replace_daemon();
    }

    /// Stop the current child, if any, and start one for the configuration in memory. An invalid
    /// configuration stops the old child too, so it can't report into settings it never had.
    pub(super) fn replace_daemon(&mut self) {
        if let Err(err) = self.stop_daemon().and_then(|_| self.start_daemon()) {
            error!(error = ?err, "Failed to restart daemon");
            self.status_message = Some(super::types::StatusMessage {
                text: format!("Restart failed: {err:#}"),
                color: STATUS_STOPPED,
            });
        }
    }

    pub fn reload_daemon_config(&mut self) {
        info!("Config reload requested - restarting daemon");
        self.restart_daemon();
    }

    fn apply_thumbnail_positions(&mut self, updates: &[ThumbnailSpatialUpdate]) -> bool {
        let Some(profile) = self.config.get_active_profile_mut() else {
            return false;
        };

        let mut layout = self
            .layouts
            .iter_mut()
            .find(|layout| layout.profile_name() == profile.profile_name);

        let mut changed = false;
        for update in updates {
            let shown = self
                .applied_config
                .as_ref()
                .and_then(|applied| applied.profile.thumbnail_settings(&update.source));
            if shown.is_some() && profile.thumbnail_settings(&update.source).is_none() {
                // Deleted or renamed in the editor. Its preview stays until that is applied.
                continue;
            }
            changed |= profile.take_reported_thumbnail_spatial(
                &update.source,
                shown,
                update.position,
                update.dimensions,
            );
            // The editor can already have these coordinates, but they still have to be saved.
            if let Some(layout) = &mut layout {
                changed |= layout.reported.take_reported_thumbnail_spatial(
                    &update.source,
                    shown,
                    update.position,
                    update.dimensions,
                );
            }
            if let Some(applied) = &mut self.applied_config {
                applied.profile.update_thumbnail_spatial(
                    &update.source,
                    update.position,
                    update.dimensions,
                );
            }
        }
        changed
    }

    fn position_save_due(&self) -> bool {
        self.last_save_attempt.elapsed() >= Duration::from_millis(AUTO_SAVE_DELAY_MS)
            && self.has_automatic_position_changes()
    }

    fn save_due_positions(&mut self) {
        if !self.position_save_due() {
            return;
        }

        self.last_save_attempt = Instant::now();
        if let Err(error) = self.persist_config(SaveMode::AutoPositions) {
            error!(error = %error, "Failed to auto-save thumbnail positions");
            self.config_status_message = Some(super::StatusMessage {
                text: format!("Position save failed: {error:#}"),
                color: crate::common::constants::manager_ui::COLOR_ERROR,
            });
        } else {
            self.config_status_message = None;
            debug!("Deferred thumbnail position auto-save completed");
        }
    }

    /// Show the error a daemon sent just before it exited, which can arrive after this poll
    /// read its messages.
    fn show_last_words(&mut self) {
        let Some(messages) = &self.daemon_status_rx else {
            return;
        };
        let mut reason = None;
        // Ends when the thread that forwards the messages sees the daemon's side close.
        while let Ok(message) = messages.recv_timeout(Duration::from_millis(100)) {
            if let DaemonMessage::Error(text) = message {
                error!("Daemon Error: {text}");
                reason = Some(text);
            }
        }
        if let Some(text) = reason {
            self.status_message = Some(super::types::StatusMessage {
                text,
                color: STATUS_STOPPED,
            });
        }
    }

    pub fn poll_daemon(&mut self) {
        // 1. Check for Bootstrap handshake
        if let Some(launch) = &self.pending_launch
            && let Ok(msg) = launch.connected.try_recv()
        {
            debug!("Received IPC channels from daemon");
            let (config_tx, status_rx) = msg;
            self.ipc_config_tx = Some(config_tx);

            // Bridge status_rx to Manager thread
            let (manager_tx, manager_rx) = mpsc::channel();
            self.daemon_status_rx = Some(manager_rx);

            std::thread::spawn(move || {
                while let Ok(msg) = status_rx.recv() {
                    if manager_tx.send(msg).is_err() {
                        break; // Manager dropped
                    }
                }
            });

            self.pending_launch = None;

            // The daemon now loads fonts and scans for windows, and can still fail. Its first
            // heartbeat comes when that is done, so it stays Starting until then.
            match self.send_initial_config_to_daemon() {
                Ok(()) => {
                    self.ipc_healthy = true;
                    self.last_heartbeat = Instant::now();
                    self.status_message = None;
                }
                Err(err) => {
                    error!(error = ?err, "Failed to send initial config to daemon");
                    let cleanup_error = self.stop_daemon().err();
                    self.clear_daemon_ipc_state();

                    let text = if let Some(cleanup_error) = cleanup_error {
                        error!(error = ?cleanup_error, "Failed to clean up daemon after bootstrap failure");
                        self.daemon_status = DaemonStatus::Crashed(None);
                        format!("Initial config failed: {err:#}; cleanup failed: {cleanup_error}")
                    } else {
                        if self.daemon_status == DaemonStatus::Starting {
                            self.daemon_status = DaemonStatus::Stopped;
                        }
                        format!("Initial config failed: {err:#}")
                    };
                    self.status_message = Some(super::types::StatusMessage {
                        text,
                        color: STATUS_STOPPED,
                    });
                    return;
                }
            }
        }

        if self
            .pending_launch
            .as_ref()
            .is_some_and(|launch| launch.started.elapsed() > DAEMON_CONNECT_TIMEOUT)
        {
            let seconds = DAEMON_CONNECT_TIMEOUT.as_secs();
            warn!(seconds, "Daemon did not connect in time; stopping it");
            if let Err(err) = self.stop_daemon() {
                error!(error = ?err, "Failed to stop a daemon that never connected");
            }
            self.status_message = Some(super::types::StatusMessage {
                text: format!("The daemon did not respond within {seconds} seconds of starting"),
                color: STATUS_STOPPED,
            });
            return;
        }

        // 2. Poll Status Messages
        let mut profile_switch_request = None;

        // Collect messages first to avoid holding an immutable borrow on self while calling mutable methods (save_config)
        let messages: Vec<DaemonMessage> = if let Some(ref rx) = self.daemon_status_rx {
            let mut msgs = Vec::new();
            while let Ok(msg) = rx.try_recv() {
                msgs.push(msg);
            }
            msgs
        } else {
            Vec::new()
        };

        for msg in messages {
            match msg {
                DaemonMessage::Log { level, message } => {
                    info!(level = %level, "Daemon: {}", message);
                }
                DaemonMessage::Error(e) => {
                    error!("Daemon Error: {}", e);
                    self.status_message = Some(crate::manager::state::StatusMessage {
                        text: e,
                        color: STATUS_STOPPED,
                    });
                }
                DaemonMessage::RefusedShortcuts(names) => {
                    const WARNING: &str = "Shortcuts in use by another application: ";
                    let shown = self.status_message.as_ref();
                    if !names.is_empty() {
                        self.status_message = Some(super::types::StatusMessage {
                            text: format!("{WARNING}{}", names.join(", ")),
                            color: STATUS_STOPPED,
                        });
                    } else if shown.is_some_and(|shown| shown.text.starts_with(WARNING)) {
                        self.status_message = None;
                    }
                }
                DaemonMessage::Status(msg) => {
                    info!("Daemon Status: {}", msg);
                    self.status_message = Some(crate::manager::state::StatusMessage {
                        text: msg,
                        color: crate::common::constants::manager_ui::STATUS_RUNNING,
                    });
                }
                DaemonMessage::PositionsChanged { updates } => {
                    if self.apply_thumbnail_positions(&updates) {
                        self.config_status_message = None;
                    }
                }
                DaemonMessage::CharacterDetected { name, is_custom } => {
                    if is_custom {
                        info!("Daemon detected custom source: {}", name);
                    } else {
                        info!("Daemon detected character: {}", name);
                    }
                }
                DaemonMessage::RequestProfileSwitch(name) => {
                    info!("Daemon requested profile switch: {}", name);
                    profile_switch_request = Some(name);
                }
                DaemonMessage::Heartbeat => {
                    if self.daemon_status == DaemonStatus::Starting {
                        info!("Daemon is ready");
                        self.daemon_status = DaemonStatus::Running;
                    }
                    self.ipc_healthy = true;
                    self.last_heartbeat = Instant::now();
                }
            }
        }

        if let Some(name) = profile_switch_request {
            if let Some(idx) = self
                .config
                .profiles
                .iter()
                .position(|p| p.profile_name == name)
            {
                self.switch_profile(idx);
            } else {
                warn!("Requested profile '{}' not found", name);
            }
        }

        self.save_due_positions();

        // IPC Health Check
        // If connected but no heartbeat for 15s, assume hung process
        if self.daemon.is_some()
            && self.ipc_healthy
            && matches!(
                self.daemon_status,
                DaemonStatus::Running | DaemonStatus::Starting
            )
            && self.last_heartbeat.elapsed() > Duration::from_secs(15)
        {
            warn!("IPC appears unhealthy (no heartbeat for 15s), restarting daemon");
            self.ipc_healthy = false;
            self.restart_daemon();
            return; // Restart will reset everything
        }

        if self.last_health_check.elapsed() < Duration::from_millis(DAEMON_CHECK_INTERVAL_MS) {
            return;
        }
        self.last_health_check = Instant::now();

        if let Some(child) = self.daemon.as_mut() {
            match child.try_wait() {
                Ok(Some(status)) => {
                    warn!(pid = child.id(), exit = ?status.code(), "Daemon exited unexpectedly");
                    self.daemon = None;
                    self.show_last_words();
                    self.daemon_status = if status.success() {
                        DaemonStatus::Stopped
                    } else {
                        DaemonStatus::Crashed(status.code())
                    };
                    self.clear_daemon_ipc_state();
                }
                Ok(None) => {}
                Err(err) => {
                    error!(error = ?err, "Failed to query daemon status");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::types::{Dimensions, Position, SourceIdentity};
    use crate::config::profile::{Config, Profile};
    use std::process::{Command, Stdio};

    #[test]
    fn invalid_cycle_groups_leave_running_daemon_and_ipc_intact() {
        let mut state = SharedState::new(Config::default(), false);
        state.config.profiles[0]
            .cycle_groups
            .push(crate::config::profile::CycleGroup::default_group());
        let child = spawn_shell("exec sleep 30");
        let pid = child.id();
        state.daemon = Some(child);
        state.daemon_status = DaemonStatus::Running;
        state.ipc_healthy = true;
        let (tx, rx) = ipc_channel::ipc::channel::<ConfigMessage>().unwrap();
        state.ipc_config_tx = Some(tx);
        state.reload_daemon_config();
        let retained_pid = state.daemon.as_ref().map(Child::id);
        let still_running = state
            .daemon
            .as_mut()
            .is_some_and(|child| child.try_wait().unwrap().is_none());
        // Reap the fixture even if the preservation assertions fail.
        if let Some(mut child) = state.daemon.take() {
            let _ = child.kill();
            child.wait().unwrap();
        }
        assert_eq!(retained_pid, Some(pid));
        assert!(still_running);
        assert_eq!(state.daemon_status, DaemonStatus::Running);
        assert!(state.ipc_healthy && state.ipc_config_tx.is_some());
        assert!(rx.try_recv().is_err());
        assert!(
            state
                .status_message
                .as_ref()
                .unwrap()
                .text
                .contains("Default")
        );
    }

    fn spawn_shell(script: &str) -> Child {
        Command::new("sh")
            .arg("-c")
            .arg(script)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("failed to spawn shell child for daemon wait test")
    }

    fn sample_spatial_update() -> ThumbnailSpatialUpdate {
        ThumbnailSpatialUpdate::new(
            SourceIdentity::eve("Character"),
            Position::new(10, 20),
            Dimensions::new(300, 200),
        )
    }

    #[test]
    fn daemon_errors_reach_the_status_line() {
        let mut state = SharedState::new(Config::default(), false);
        let (sender, receiver) = mpsc::channel();
        state.daemon_status_rx = Some(receiver);
        let mut shown_after = |message| {
            sender.send(message).unwrap();
            state.poll_daemon();
            let status = state.status_message.as_ref();
            status.map(|status| (status.text.clone(), status.color))
        };
        let refused = |names: &[&str]| {
            DaemonMessage::RefusedShortcuts(names.iter().map(|name| (*name).into()).collect())
        };
        let warning = "Shortcuts in use by another application: Ctrl+F2, F1".to_string();
        assert_eq!(
            shown_after(refused(&["Ctrl+F2", "F1"])),
            Some((warning, STATUS_STOPPED))
        );
        assert_eq!(shown_after(refused(&[])), None);

        // Shortcuts that work again say nothing about another problem.
        let error = Some(("No fonts".to_string(), STATUS_STOPPED));
        assert_eq!(shown_after(DaemonMessage::Error("No fonts".into())), error);
        assert_eq!(shown_after(refused(&[])), error);
    }

    fn deliver_positions(state: &mut SharedState, updates: Vec<ThumbnailSpatialUpdate>) {
        let (sender, receiver) = mpsc::channel();
        state.daemon_status_rx = Some(receiver);
        sender
            .send(DaemonMessage::PositionsChanged { updates })
            .expect("position batch should enter the manager queue");
        state.poll_daemon();
    }

    fn queue_bootstrap(state: &mut SharedState, bootstrap: BootstrapMessage) {
        let (sender, connected) = mpsc::channel();
        state.pending_launch = Some(PendingLaunch {
            connected,
            endpoint: String::new(),
            started: Instant::now(),
        });
        sender
            .send(bootstrap)
            .expect("bootstrap message should enter the Manager queue");
    }

    /// The endpoint's directory exists exactly as long as the waiting thread holds the socket.
    fn assert_wait_ends(endpoint: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while std::path::Path::new(endpoint).exists() {
            assert!(Instant::now() < deadline, "still waiting on {endpoint}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// The stand-in child never connects.
    fn unconnected_launch(state: &mut SharedState) -> String {
        state.start_daemon().unwrap();
        let endpoint = state.pending_launch.as_ref().unwrap().endpoint.clone();
        assert!(std::path::Path::new(&endpoint).exists());
        endpoint
    }

    #[test]
    fn launches_that_never_connect_leave_nothing_behind() {
        let mut state = SharedState::new(Config::default(), false);
        for cancelled in [true, false] {
            let endpoint = unconnected_launch(&mut state);
            if cancelled {
                state.stop_daemon().unwrap();
            } else {
                // The child fails by itself, and the health check finds out.
                state.daemon.as_mut().unwrap().kill().unwrap();
                state.daemon.as_mut().unwrap().wait().unwrap();
                state.last_health_check -= Duration::from_secs(1);
                state.poll_daemon();
            }
            assert!(state.daemon.is_none() && state.pending_launch.is_none());
            assert_eq!(state.daemon_status, DaemonStatus::Crashed(None));
            assert_wait_ends(&endpoint);
        }
    }

    #[test]
    fn a_daemon_that_fails_while_starting_says_why() {
        let mut state = SharedState::new(Config::default(), false);
        let mut child = spawn_shell("exit 1");
        child.wait().unwrap();
        state.daemon = Some(child);
        state.daemon_status = DaemonStatus::Starting;
        state.last_health_check -= Duration::from_secs(1);
        // The exit is noticed before the message that explains it.
        let (sender, receiver) = mpsc::channel();
        state.daemon_status_rx = Some(receiver);
        let forwarder = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            sender
                .send(DaemonMessage::Error("The daemon failed: no fonts".into()))
                .unwrap();
        });
        state.poll_daemon();
        forwarder.join().unwrap();
        assert_eq!(state.daemon_status, DaemonStatus::Crashed(Some(1)));
        let status = state.status_message.expect("the reason should be shown");
        assert_eq!(status.text, "The daemon failed: no fonts");
    }

    #[test]
    fn a_launch_that_never_connects_is_stopped_after_the_time_limit() {
        let mut state = SharedState::new(Config::default(), false);
        let endpoint = unconnected_launch(&mut state);
        state.poll_daemon();
        assert_eq!(state.daemon_status, DaemonStatus::Starting);

        state.pending_launch.as_mut().unwrap().started -=
            DAEMON_CONNECT_TIMEOUT + Duration::from_secs(1);
        state.poll_daemon();

        assert_eq!(state.daemon_status, DaemonStatus::Crashed(None));
        assert!(state.daemon.is_none());
        assert_wait_ends(&endpoint);
        let status = state.status_message.expect("the timeout should be shown");
        assert!(status.text.contains("did not respond"), "{}", status.text);
    }

    #[test]
    fn wait_for_child_exit_returns_completed_status() {
        let mut child = spawn_shell("exit 0");

        let status = wait_for_child_exit(&mut child, Duration::from_secs(1))
            .expect("wait helper should not error")
            .expect("child should exit before timeout");

        assert!(status.success());
    }

    #[test]
    fn wait_for_child_exit_returns_none_on_timeout() {
        let mut child = spawn_shell("sleep 5");

        let status = wait_for_child_exit(&mut child, Duration::from_millis(10))
            .expect("wait helper should not error");

        assert!(status.is_none());
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn successful_bootstrap_sends_initial_config_and_marks_daemon_running() {
        let mut state = SharedState::new(Config::default(), false);
        state.daemon_status = DaemonStatus::Starting;
        state.status_message = Some(crate::manager::state::StatusMessage {
            text: "Initial config failed: previous attempt".to_string(),
            color: STATUS_STOPPED,
        });

        let (config_sender, config_receiver) =
            ipc_channel::ipc::channel::<ConfigMessage>().unwrap();
        let (status_sender, status_receiver) =
            ipc_channel::ipc::channel::<DaemonMessage>().unwrap();
        queue_bootstrap(&mut state, (config_sender, status_receiver));

        state.poll_daemon();

        assert!(matches!(
            config_receiver.recv().unwrap(),
            ConfigMessage::InitialConfig(_)
        ));
        assert_eq!(state.daemon_status, DaemonStatus::Starting);
        assert!(state.ipc_healthy);
        assert!(state.status_message.is_none());

        // What it reports while starting does not mean that it is ready.
        let mut poll_until = |done: fn(&SharedState) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !done(&state) && Instant::now() < deadline {
                state.poll_daemon();
            }
            (
                state.daemon_status,
                state
                    .status_message
                    .as_ref()
                    .map(|message| message.text.clone()),
            )
        };
        status_sender
            .send(DaemonMessage::Error("F1 is taken".into()))
            .unwrap();
        assert_eq!(
            poll_until(|state| state.status_message.is_some()),
            (DaemonStatus::Starting, Some("F1 is taken".into()))
        );
        status_sender.send(DaemonMessage::Heartbeat).unwrap();
        assert_eq!(
            poll_until(|state| state.daemon_status == DaemonStatus::Running),
            (DaemonStatus::Running, Some("F1 is taken".into()))
        );
        assert!(state.pending_launch.is_none());
        assert!(state.ipc_config_tx.is_some());
        assert!(state.daemon_status_rx.is_some());

        drop(status_sender);
    }

    #[test]
    fn failed_bootstrap_cleans_up_without_marking_daemon_running() {
        let mut state = SharedState::new(Config::default(), false);
        state.daemon = Some(spawn_shell("exit 0"));
        state.daemon_status = DaemonStatus::Starting;
        state.ipc_healthy = true;

        let (config_sender, config_receiver) =
            ipc_channel::ipc::channel::<ConfigMessage>().unwrap();
        drop(config_receiver);
        let (status_sender, status_receiver) =
            ipc_channel::ipc::channel::<DaemonMessage>().unwrap();
        queue_bootstrap(&mut state, (config_sender, status_receiver));

        state.poll_daemon();

        assert_eq!(state.daemon_status, DaemonStatus::Stopped);
        assert!(state.daemon.is_none());
        assert!(!state.ipc_healthy);
        assert!(state.ipc_config_tx.is_none());
        assert!(state.pending_launch.is_none());
        assert!(state.daemon_status_rx.is_none());
        assert!(
            state
                .status_message
                .as_ref()
                .is_some_and(|message| message.text.starts_with("Initial config failed:"))
        );

        drop(status_sender);
    }

    #[test]
    fn applies_entire_spatial_batch_before_reporting_change() {
        let mut state = SharedState::new(Config::default(), false);
        let updates = vec![
            ThumbnailSpatialUpdate::new(
                SourceIdentity::eve("Shared Name"),
                Position::new(10, 20),
                Dimensions::new(300, 200),
            ),
            ThumbnailSpatialUpdate::new(
                SourceIdentity::custom("Shared Name"),
                Position::new(40, 50),
                Dimensions::new(640, 360),
            ),
        ];

        assert!(state.apply_thumbnail_positions(&updates));
        let profile = state
            .config
            .get_active_profile()
            .expect("default config should have an active profile");
        assert_eq!(profile.character_thumbnails["Shared Name"].x, 10);
        assert_eq!(profile.character_thumbnails["Shared Name"].y, 20);
        assert_eq!(
            profile.character_thumbnails["Shared Name"].dimensions,
            Dimensions::new(300, 200)
        );
        assert_eq!(profile.custom_source_thumbnails["Shared Name"].x, 40);
        assert_eq!(profile.custom_source_thumbnails["Shared Name"].y, 50);
        assert_eq!(
            profile.custom_source_thumbnails["Shared Name"].dimensions,
            Dimensions::new(640, 360)
        );
        assert!(!state.apply_thumbnail_positions(&updates));
    }

    #[test]
    fn a_position_save_is_due_after_the_delay_and_only_for_automatic_moves() {
        let mut state = SharedState::new(Config::default(), false);
        let waited = Instant::now() - Duration::from_millis(AUTO_SAVE_DELAY_MS);
        for automatic in [true, false] {
            state.config.profiles[0].thumbnail_auto_save_position = automatic;
            state.last_save_attempt = waited;
            assert_eq!(state.position_save_due(), automatic && has_moves(&state));
            state.apply_thumbnail_positions(&[sample_spatial_update()]);
            assert_eq!(state.position_save_due(), automatic);
            state.last_save_attempt = Instant::now();
            assert!(!state.position_save_due());
        }
        assert!(state.has_unsaved_changes() && !state.settings_changed);
    }

    #[test]
    fn position_auto_save_preserves_unreadable_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, b"{broken").unwrap();
        let mut state = SharedState::at_path(Config::default(), &path);
        state.config.profiles[0].thumbnail_auto_save_position = true;
        state.apply_thumbnail_positions(&[sample_spatial_update()]);
        state.last_save_attempt = Instant::now() - Duration::from_millis(AUTO_SAVE_DELAY_MS);

        state.save_due_positions();

        assert_eq!(std::fs::read(&path).unwrap(), b"{broken");
        assert!(state.config_load_error.is_some());
        assert!(state.has_automatic_position_changes());
        Config::default().save_to(&path).unwrap();
        let repaired = std::fs::read(&path).unwrap();
        state.config.global.window_width = 999;
        state.last_save_attempt = Instant::now() - Duration::from_millis(AUTO_SAVE_DELAY_MS);
        state.save_due_positions();
        assert_eq!(std::fs::read(&path).unwrap(), repaired);
        assert!(state.has_automatic_position_changes());
    }

    fn position_test_state(auto_save: bool) -> (tempfile::TempDir, SharedState) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut config = Config::default();
        config.profiles[0].thumbnail_auto_save_position = auto_save;
        config.profiles[0].thumbnail_opacity = 75;
        config.save_to(&path).unwrap();
        (dir, SharedState::at_path(config, &path))
    }

    fn has_moves(state: &SharedState) -> bool {
        state.layouts.iter().any(|layout| layout.has_moves())
    }

    fn flush_positions(state: &mut SharedState) {
        state.last_save_attempt = Instant::now() - Duration::from_millis(AUTO_SAVE_DELAY_MS);
        state.poll_daemon();
    }

    #[test]
    fn position_saves_preserve_unapplied_edits() {
        for automatic in [true, false] {
            let (_dir, mut state) = position_test_state(automatic);
            state.config.profiles[0].thumbnail_opacity = 42;
            state.settings_changed = true;
            deliver_positions(&mut state, vec![sample_spatial_update()]);
            if automatic {
                flush_positions(&mut state);
            } else {
                state.save_thumbnail_positions().unwrap();
            }
            let disk = Config::read_from(&state.config_path).unwrap();
            assert_eq!(disk.profiles[0].thumbnail_opacity, 75);
            assert_eq!(disk.profiles[0].character_thumbnails["Character"].x, 10);
            assert_eq!(state.config.profiles[0].thumbnail_opacity, 42);
            assert!(state.settings_changed && state.has_unsaved_changes());
            assert!(!has_moves(&state));
            state.discard_changes().unwrap();
            assert_eq!(state.config.profiles[0].thumbnail_opacity, 75);
            assert_eq!(
                state.config.profiles[0].character_thumbnails["Character"].x,
                10
            );
            assert!(!state.has_unsaved_changes());
        }
    }

    #[test]
    fn deferred_position_batches_save_latest_geometry_without_daemon_restart() {
        let (_dir, mut state) = position_test_state(true);
        let (tx, rx) = ipc_channel::ipc::channel::<ConfigMessage>().unwrap();
        state.ipc_config_tx = Some(tx);
        deliver_positions(&mut state, vec![sample_spatial_update()]);
        let updates = vec![
            ThumbnailSpatialUpdate::new(
                SourceIdentity::eve("Character"),
                Position::new(50, 60),
                Dimensions::new(400, 300),
            ),
            ThumbnailSpatialUpdate::new(
                SourceIdentity::eve("Other"),
                Position::new(70, 80),
                Dimensions::new(200, 100),
            ),
        ];
        deliver_positions(&mut state, updates);
        assert!(
            Config::read_from(&state.config_path).unwrap().profiles[0]
                .character_thumbnails
                .is_empty()
        );
        assert!(state.has_unsaved_changes());
        flush_positions(&mut state);
        let disk = Config::read_from(&state.config_path).unwrap();
        assert_eq!(disk.profiles[0].character_thumbnails["Character"].x, 50);
        assert_eq!(disk.profiles[0].character_thumbnails["Other"].y, 80);
        assert!(!state.has_unsaved_changes());
        // The daemon owns live geometry: nothing is sent back, and it keeps its channel.
        assert!(matches!(
            rx.try_recv(),
            Err(ipc_channel::TryRecvError::Empty)
        ));
        assert!(state.ipc_config_tx.is_some());
    }

    fn rule(alias: &str) -> crate::config::profile::CustomWindowRule {
        serde_json::from_value(serde_json::json!({ "alias": alias })).unwrap()
    }

    fn spatial(source: SourceIdentity, x: i16) -> ThumbnailSpatialUpdate {
        ThumbnailSpatialUpdate::new(source, Position::new(x, 20), Dimensions::new(300, 200))
    }

    #[test]
    fn an_unsaved_custom_source_stays_out_of_automatic_saves_without_blocking_them() {
        let (_dir, mut state) = position_test_state(true);
        let path = state.config_path.clone();
        // A field this version doesn't know makes any rewrite visible.
        let mut json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        json["field_from_a_newer_version"] = true.into();
        std::fs::write(&path, json.to_string()).unwrap();
        // Refresh applied this rule without saving it, and its window was already open.
        state.config.profiles[0]
            .custom_windows
            .push(rule("Browser"));
        state.settings_changed = true;

        let browser = spatial(SourceIdentity::custom("Browser"), 5);
        deliver_positions(&mut state, vec![browser]);
        flush_positions(&mut state);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), json.to_string());

        deliver_positions(&mut state, vec![spatial(SourceIdentity::eve("Bob"), 70)]);
        flush_positions(&mut state);
        let disk = Config::read_from(&path).unwrap();
        assert_eq!(disk.profiles[0].character_thumbnails["Bob"].x, 70);
        assert!(disk.profiles[0].custom_source_thumbnails.is_empty());
        assert!(state.config_status_message.is_none());
        assert!(!has_moves(&state) && state.has_unsaved_changes());

        // The tray action refuses to save geometry for an unsaved rule. Save & Apply saves both.
        assert!(state.save_thumbnail_positions().is_err());
        state.save_config(SaveMode::Explicit).unwrap();
        let disk = Config::read_from(&path).unwrap();
        assert_eq!(disk.profiles[0].custom_source_thumbnails["Browser"].x, 5);
    }

    #[test]
    fn disabling_auto_save_keeps_geometry_for_manual_save() {
        let (_dir, mut state) = position_test_state(true);
        deliver_positions(&mut state, vec![sample_spatial_update()]);
        state.config.profiles[0].thumbnail_auto_save_position = false;
        state.settings_changed = true;
        flush_positions(&mut state);
        assert!(!state.has_automatic_position_changes());
        assert!(state.has_unsaved_changes());
        assert!(
            Config::read_from(&state.config_path).unwrap().profiles[0]
                .character_thumbnails
                .is_empty()
        );
        state.save_thumbnail_positions().unwrap();
        let disk = Config::read_from(&state.config_path).unwrap();
        assert!(disk.profiles[0].thumbnail_auto_save_position);
        assert_eq!(disk.profiles[0].character_thumbnails["Character"].x, 10);
        assert!(state.settings_changed);
        assert!(!has_moves(&state));
    }

    /// A Manager whose child has received its configuration, as after a normal start.
    fn running_state(config: &Config, path: &std::path::Path) -> SharedState {
        config.save_to(path).unwrap();
        let mut state = SharedState::at_path(config.clone(), path);
        state.start_daemon().unwrap();
        apply_config(&mut state);
        state
    }

    /// Send the current child its configuration. It is still starting afterwards.
    fn send_config(state: &mut SharedState) {
        let (tx, _rx) = ipc_channel::ipc::channel::<ConfigMessage>().unwrap();
        state.pending_launch = None;
        state.ipc_config_tx = Some(tx);
        state.send_initial_config_to_daemon().unwrap();
        // Stopping a child without a command channel kills it at once.
        state.ipc_config_tx = None;
    }

    /// Finish starting the current child.
    fn apply_config(state: &mut SharedState) {
        send_config(state);
        heartbeat(state);
    }

    fn pid(state: &SharedState) -> Option<u32> {
        state.daemon.as_ref().map(Child::id)
    }

    /// Two profiles; "A" is selected and knows one pilot and one custom source.
    fn two_profiles(auto_save: bool) -> Config {
        let mut config = Config {
            profiles: ["A", "B"]
                .map(|name| Profile::default_with_name(name.into(), String::new()))
                .to_vec(),
            ..Config::default()
        };
        config.global.selected_profile = "A".into();
        for profile in &mut config.profiles {
            profile.thumbnail_auto_save_position = auto_save;
            profile.custom_windows.push(rule("Browser"));
        }
        for source in [
            SourceIdentity::eve("Alice"),
            SourceIdentity::custom("Browser"),
        ] {
            config.profiles[0].update_thumbnail_spatial(
                &source,
                Position::new(10, 20),
                Dimensions::new(300, 200),
            );
        }
        config
    }

    #[test]
    fn discard_restarts_the_daemon_only_when_it_runs_other_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let config = two_profiles(true);
        for refreshed in [false, true] {
            let mut state = running_state(&config, &path);
            state.config.profiles[0].thumbnail_opacity = 42;
            state.settings_changed = true;
            if refreshed {
                // Tray Refresh runs the edit without saving it.
                state.reload_daemon_config();
                apply_config(&mut state);
            }
            let before = pid(&state);
            state.discard_changes().unwrap();
            assert!(pid(&state).is_some());
            assert_eq!(pid(&state) != before, refreshed);
            assert_eq!(state.config.profiles, config.profiles);
            assert!(!state.has_unsaved_changes());
            state.stop_daemon().unwrap();
        }
    }

    #[test]
    fn discard_keeps_the_daemon_after_saved_moves_and_reverts_unsaved_ones() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        for automatic in [true, false] {
            let mut state = running_state(&two_profiles(automatic), &path);
            move_both(&mut state, 777);
            deliver_positions(&mut state, vec![spatial(SourceIdentity::eve("New"), 90)]);
            flush_positions(&mut state);
            let before = pid(&state);
            state.discard_changes().unwrap();
            assert_eq!(pid(&state) == before, automatic);
            let pilots = &state.config.profiles[0].character_thumbnails;
            assert_eq!(pilots.contains_key("New"), automatic);
            let expected = if automatic { 777 } else { 10 };
            assert_eq!(layout_x(&state.config), [expected; 2]);
            state.stop_daemon().unwrap();
        }
    }

    #[test]
    fn a_replaced_profile_never_receives_moves_from_the_old_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let stale = || DaemonMessage::PositionsChanged {
            updates: vec![spatial(SourceIdentity::eve("Alice"), 88)],
        };

        // Another writer selects B while a move for A is already queued.
        let mut config = two_profiles(true);
        let mut state = running_state(&config, &path);
        let (sender, receiver) = mpsc::channel();
        state.daemon_status_rx = Some(receiver);
        config.global.selected_profile = "B".into();
        config.save_to(&path).unwrap();
        sender.send(stale()).unwrap();
        state.discard_changes().unwrap();
        state.poll_daemon();
        assert!(
            sender.send(stale()).is_err(),
            "the old channel must be retired"
        );
        assert_eq!(state.config.profiles, config.profiles);
        state.stop_daemon().unwrap();

        // The file can name B while the daemon refuses its settings. The old child must still go.
        let mut state = running_state(&two_profiles(true), &path);
        let (sender, receiver) = mpsc::channel();
        state.daemon_status_rx = Some(receiver);
        config.profiles[1].custom_windows.push(rule("Browser"));
        config.save_to(&path).unwrap();
        state.discard_changes().unwrap();
        assert!(sender.send(stale()).is_err());
        assert!(state.daemon.is_none());
        assert!(state.status_message.unwrap().text.contains("not started"));
    }

    #[test]
    fn discard_leaves_a_stopped_or_starting_daemon_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let config = two_profiles(true);
        config.save_to(&path).unwrap();
        let mut state = SharedState::at_path(config, &path);
        state.config.profiles[0].thumbnail_opacity = 42;
        state.discard_changes().unwrap();
        assert!(state.daemon.is_none());

        // A child that has not connected yet will be sent the reloaded settings.
        state.config.profiles[0].thumbnail_opacity = 42;
        state.start_daemon().unwrap();
        let before = pid(&state);
        state.discard_changes().unwrap();
        assert_eq!(pid(&state), before);
        assert!(state.pending_launch.is_some());
        state.stop_daemon().unwrap();
    }

    #[test]
    fn a_profile_change_that_cannot_be_saved_is_undone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let config = two_profiles(true);
        let mut state = running_state(&config, &path);
        let before = pid(&state);
        // The deletion of the active profile, as the dialog applies it.
        let delete_active = |state: &mut SharedState| {
            state.config.profiles.remove(0);
            state.config.global.selected_profile = "B".into();
            state.commit_profile_change(config.clone(), 0)
        };

        std::fs::write(&path, b"{broken").unwrap();
        assert!(delete_active(&mut state).is_err());
        assert_eq!(state.config.profiles, config.profiles);
        assert_eq!(state.config.global.selected_profile, "A");
        assert_eq!((state.selected_profile_idx, pid(&state)), (0, before));
        // The daemon still runs A, and its moves still reach A.
        move_both(&mut state, 88);
        assert_eq!(layout_x(&state.config), [88; 2]);
        assert!(state.config.profiles[1].character_thumbnails.is_empty());

        config.save_to(&path).unwrap();
        state.config_load_error = None;
        delete_active(&mut state).unwrap();
        assert_eq!(Config::read_from(&path).unwrap().profiles.len(), 1);
        state.stop_daemon().unwrap();
    }

    /// The pilot's and the custom source's horizontal position in profile A.
    fn layout_x(config: &Config) -> [i16; 2] {
        let profile = &config.profiles[0];
        [
            profile.character_thumbnails["Alice"].x,
            profile.custom_source_thumbnails["Browser"].x,
        ]
    }

    fn move_both(state: &mut SharedState, x: i16) {
        let sources = [
            SourceIdentity::eve("Alice"),
            SourceIdentity::custom("Browser"),
        ];
        deliver_positions(state, sources.map(|source| spatial(source, x)).to_vec());
    }

    #[test]
    fn leaving_a_profile_drops_its_moves_unless_they_are_saved_automatically() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        for (automatic, kept) in [(false, [10; 2]), (true, [777; 2])] {
            let mut state = running_state(&two_profiles(automatic), &path);
            move_both(&mut state, 777);
            for profile in [1, 0] {
                assert!(state.switch_profile(profile));
                apply_config(&mut state);
                assert_eq!(layout_x(&state.config), kept);
                assert!(!state.has_unsaved_changes());
                state.save_thumbnail_positions().unwrap();
                assert_eq!(layout_x(&Config::read_from(&path).unwrap()), kept);
            }
            state.stop_daemon().unwrap();
        }
    }

    #[test]
    fn a_restart_takes_over_the_layout_in_the_file_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut state = running_state(&two_profiles(false), &path);
        move_both(&mut state, 777);
        deliver_positions(&mut state, vec![spatial(SourceIdentity::eve("New"), 888)]);
        state.config.profiles[0].thumbnail_opacity = 42;

        // A daemon that never got its settings changes nothing.
        let (tx, _) = ipc_channel::ipc::channel::<ConfigMessage>().unwrap();
        state.ipc_config_tx = Some(tx);
        assert!(state.send_initial_config_to_daemon().is_err());
        assert_eq!(layout_x(&state.config), [777; 2]);

        // Someone else moved Browser in the file.
        let mut disk = Config::read_from(&path).unwrap();
        let saved = &mut disk.profiles[0].custom_source_thumbnails;
        saved.get_mut("Browser").unwrap().x = 50;
        disk.save_to(&path).unwrap();
        apply_config(&mut state);
        assert_eq!(layout_x(&state.config), [10, 50]);
        let profile = &state.config.profiles[0];
        assert_eq!(profile.thumbnail_opacity, 42);
        assert_eq!(profile.character_thumbnails["New"].x, 888);
        assert!(has_moves(&state));

        // Without a readable file the daemon gets the layout in memory.
        move_both(&mut state, 999);
        std::fs::write(&path, b"{broken").unwrap();
        apply_config(&mut state);
        assert_eq!(layout_x(&state.config), [999; 2]);
        state.stop_daemon().unwrap();
    }

    fn alice(config: &Config) -> (i16, u16) {
        let settings = &config.profiles[0].character_thumbnails["Alice"];
        (settings.x, settings.dimensions.width)
    }

    /// Alice's position and width in the editor and in the file, after steps that start from
    /// (10, 300) in both. The daemon reports the whole geometry even if only one part changed.
    #[test]
    fn moves_on_the_screen_and_edits_in_the_editor_are_saved_separately() {
        #[derive(Clone, Copy, Debug)]
        enum Step {
            Report(i16, u16),
            Edit(i16, u16),
            AutoSave,
            SavePositions,
            Save(SaveMode),
            Restart,
            Discard,
        }
        use SaveMode::{Explicit, Implicit};
        use Step::*;
        type Case = (bool, &'static [Step], (i16, u16), (i16, u16));
        let cases: [Case; 14] = [
            // Only what moved is saved automatically. The size waits for Save & Apply.
            (
                true,
                &[Edit(10, 640), Report(777, 300), AutoSave],
                (777, 640),
                (777, 300),
            ),
            (
                false,
                &[Edit(10, 640), Report(777, 300), AutoSave],
                (777, 640),
                (10, 300),
            ),
            (
                false,
                &[Edit(10, 640), Report(777, 300), Save(Explicit)],
                (777, 640),
                (777, 640),
            ),
            (
                true,
                &[Edit(10, 640), Report(777, 300), AutoSave, Discard],
                (777, 300),
                (777, 300),
            ),
            // A move to where the editor already has the preview still has to be saved.
            (
                true,
                &[Edit(777, 640), Report(777, 300), AutoSave],
                (777, 640),
                (777, 300),
            ),
            (
                true,
                &[Edit(10, 640), SavePositions, Report(777, 300), AutoSave],
                (777, 640),
                (777, 640),
            ),
            // A client that starts reports the geometry it was given, which is no move.
            (false, &[Edit(5, 640), Report(10, 300)], (5, 640), (10, 300)),
            // With automatic saving off, a restart undoes moves but not edits.
            (
                false,
                &[Report(777, 300), Edit(777, 640), Restart, SavePositions],
                (10, 640),
                (10, 640),
            ),
            (
                false,
                &[Report(10, 500), Edit(5, 500), Restart],
                (5, 300),
                (10, 300),
            ),
            (
                false,
                &[Report(777, 300), Restart, Save(Explicit)],
                (10, 300),
                (10, 300),
            ),
            (
                false,
                &[Report(777, 300), Restart, Report(555, 300), SavePositions],
                (555, 300),
                (555, 300),
            ),
            (
                true,
                &[Report(777, 300), Restart, AutoSave],
                (777, 300),
                (777, 300),
            ),
            // So does a save that switches profiles.
            (
                false,
                &[Report(777, 300), Edit(777, 640), Save(Implicit)],
                (777, 640),
                (10, 640),
            ),
            (
                false,
                &[Edit(10, 480), Save(Implicit), Edit(10, 640), Save(Implicit)],
                (10, 640),
                (10, 640),
            ),
        ];
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        for (automatic, steps, editor, file) in cases {
            let config = two_profiles(automatic);
            config.save_to(&path).unwrap();
            let mut state = SharedState::at_path(config, &path);
            send_config(&mut state);
            for &step in steps {
                match step {
                    Report(x, width) => {
                        let mut update = spatial(SourceIdentity::eve("Alice"), x);
                        update.dimensions.width = width;
                        deliver_positions(&mut state, vec![update]);
                    }
                    Edit(x, width) => {
                        let pilots = &mut state.config.profiles[0].character_thumbnails;
                        let alice = pilots.get_mut("Alice").unwrap();
                        (alice.x, alice.dimensions.width) = (x, width);
                    }
                    AutoSave => flush_positions(&mut state),
                    SavePositions => state.save_thumbnail_positions().unwrap(),
                    Save(mode) => state.save_config(mode).unwrap(),
                    Restart => send_config(&mut state),
                    Discard => state.discard_changes().unwrap(),
                }
            }
            let saved = Config::read_from(&path).unwrap();
            assert_eq!(
                (alice(&state.config), alice(&saved)),
                (editor, file),
                "{steps:?}"
            );
        }
    }

    #[test]
    fn an_automatic_size_is_saved_as_shown_unless_that_is_an_unsaved_edit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        for (edited, shown, saved) in [(false, 300, 300), (true, 640, 0)] {
            let mut config = two_profiles(true);
            let pilots = &mut config.profiles[0].character_thumbnails;
            pilots.get_mut("Alice").unwrap().dimensions = Dimensions::new(0, 0);
            config.save_to(&path).unwrap();
            let mut state = SharedState::at_path(config, &path);
            if edited {
                let pilots = &mut state.config.profiles[0].character_thumbnails;
                pilots.get_mut("Alice").unwrap().dimensions = Dimensions::new(640, 200);
            }
            send_config(&mut state);
            let mut update = spatial(SourceIdentity::eve("Alice"), 777);
            update.dimensions.width = shown;
            deliver_positions(&mut state, vec![update]);
            flush_positions(&mut state);
            assert_eq!(alice(&state.config), (777, shown));
            assert_eq!(alice(&Config::read_from(&path).unwrap()), (777, saved));
        }
    }

    /// Its preview stays on the screen until the edit is applied, and can be moved until then.
    #[test]
    fn a_source_renamed_or_deleted_in_the_editor_does_not_come_back_when_its_preview_moves() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let config = two_profiles(true);
        config.save_to(&path).unwrap();
        let mut state = SharedState::at_path(config, &path);
        send_config(&mut state);
        let profile = &mut state.config.profiles[0];
        profile.rename_custom_source_alias(0, "News").unwrap();
        profile.character_thumbnails.remove("Alice");
        let edited = profile.clone();
        move_both(&mut state, 777);
        assert_eq!(state.config.profiles[0], edited);
        assert!(!has_moves(&state));
    }

    fn heartbeat(state: &mut SharedState) {
        let (sender, receiver) = mpsc::channel();
        state.daemon_status_rx = Some(receiver);
        state.ipc_healthy = false;
        state.last_heartbeat -= Duration::from_secs(20);
        sender.send(DaemonMessage::Heartbeat).unwrap();
        state.poll_daemon();
        assert_eq!(state.daemon_status, DaemonStatus::Running);
        assert!(state.ipc_healthy);
        assert!(state.last_heartbeat.elapsed() < Duration::from_secs(10));
    }

    /// Someone changes the file while the Manager runs, and then a preview is moved.
    #[test]
    fn automatic_saves_keep_what_was_changed_in_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut config = two_profiles(true);
        let alice = config.profiles[0].character_thumbnails["Alice"].clone();
        for name in ["Bob", "Removed"] {
            let pilots = &mut config.profiles[0].character_thumbnails;
            pilots.insert(name.into(), alice.clone());
        }
        let mut state = running_state(&config, &path);
        let pilots = &mut config.profiles[0].character_thumbnails;
        pilots.get_mut("Bob").unwrap().x = 1234;
        pilots.get_mut("Alice").unwrap().dimensions = Dimensions::new(640, 360);
        pilots.remove("Removed");
        config.save_to(&path).unwrap();

        deliver_positions(
            &mut state,
            vec![
                spatial(SourceIdentity::eve("Alice"), 777),
                spatial(SourceIdentity::eve("New"), 888),
                spatial(SourceIdentity::eve("Removed"), 999),
            ],
        );
        flush_positions(&mut state);

        let pilots = &mut config.profiles[0].character_thumbnails;
        pilots.get_mut("Alice").unwrap().x = 777;
        let new = crate::common::types::CharacterSettings::new(888, 20, 300, 200);
        pilots.insert("New".into(), new);
        assert_eq!(Config::read_from(&path).unwrap().profiles, config.profiles);
        assert!(!state.has_unsaved_changes());
        state.stop_daemon().unwrap();
    }

    #[test]
    fn an_idle_exit_adds_new_previews_but_no_moves_and_none_that_were_removed_from_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut config = two_profiles(false);
        config.save_to(&path).unwrap();
        let mut state = SharedState::at_path(config.clone(), &path);
        send_config(&mut state);
        config.profiles[0].character_thumbnails.clear();
        config.save_to(&path).unwrap();
        move_both(&mut state, 777);
        deliver_positions(&mut state, vec![spatial(SourceIdentity::eve("New"), 888)]);

        state.save_on_exit().unwrap();

        let new = crate::common::types::CharacterSettings::new(888, 20, 300, 200);
        let pilots = &mut config.profiles[0].character_thumbnails;
        pilots.insert("New".into(), new);
        assert_eq!(Config::read_from(&path).unwrap().profiles, config.profiles);
    }
}
