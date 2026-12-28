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
        self.ipc_status_rx = None;
        self.pending_launch = None;
        self.daemon_status_rx = None;
        self.applied_config = None;
        self.dropped_moves.clear();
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

        let mut changed = false;
        for update in updates {
            let known = if update.source.kind.is_custom() {
                profile
                    .custom_source_thumbnails
                    .contains_key(&update.source.name)
            } else {
                profile
                    .character_thumbnails
                    .contains_key(&update.source.name)
            };
            if !known {
                self.discovered_sources
                    .insert((profile.profile_name.clone(), update.source.clone()));
            }
            let shown = self
                .applied_config
                .as_ref()
                .and_then(|applied| applied.profile.thumbnail_settings(&update.source));
            changed |= profile.take_reported_thumbnail_spatial(
                &update.source,
                shown,
                update.position,
                update.dimensions,
            );
            let synced = self
                .synced_profiles
                .iter_mut()
                .find(|synced| synced.profile_name == profile.profile_name);
            if let Some(synced) = synced {
                // The editor can already have these coordinates, but they still have to be saved.
                changed |= synced.take_reported_thumbnail_spatial(
                    &update.source,
                    shown,
                    update.position,
                    update.dimensions,
                );
            }
            // Recorded even when the editor already has these coordinates.
            if let Some(applied) = &mut self.applied_config {
                applied.record_spatial(&update.source, update.position, update.dimensions);
            }
        }
        changed
    }

    fn position_save_due(&self) -> bool {
        self.pending_position_save
            && self.last_save_attempt.elapsed() >= Duration::from_millis(AUTO_SAVE_DELAY_MS)
    }

    fn flush_pending_position_save(&mut self) {
        self.pending_position_save = self.has_automatic_position_changes();
        // Automatic saving can be turned on while a daemon starts. Moves it doesn't show go first.
        if !self.position_save_due() || !self.dropped_moves.is_empty() {
            return;
        }

        self.last_save_attempt = Instant::now();
        if let Err(error) = self.persist_config(SaveMode::AutoPositions) {
            error!(error = %error, "Failed to auto-save thumbnail positions");
            self.pending_position_save = true;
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
                    let changed = self.apply_thumbnail_positions(&updates);
                    if !changed {
                        continue;
                    }

                    let auto_save = self
                        .config
                        .get_active_profile()
                        .map(|p| p.thumbnail_auto_save_position)
                        .unwrap_or(false);

                    debug!("Position changed: auto_save={}", auto_save);
                    self.spatial_dirty_profiles
                        .insert(self.config.global.selected_profile.clone());
                    self.config_status_message = None;

                    if auto_save {
                        self.pending_position_save = true;
                        self.flush_pending_position_save();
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
                        self.forget_dropped_moves();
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

        self.flush_pending_position_save();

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
            for _ in 0..50 {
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
    fn a_child_that_connects_too_late_cannot_reach_the_next_launch() {
        let mut state = SharedState::new(Config::default(), false);
        let old = unconnected_launch(&mut state);
        state.restart_daemon();
        assert_wait_ends(&old);
        assert!(IpcSender::<BootstrapMessage>::connect(old).is_err());
        state.poll_daemon();
        assert_eq!(state.daemon_status, DaemonStatus::Starting);

        // The new launch still accepts its own child.
        let endpoint = state.pending_launch.as_ref().unwrap().endpoint.clone();
        let (config_tx, config_rx) = ipc_channel::ipc::channel().unwrap();
        let (status_tx, status_rx) = ipc_channel::ipc::channel().unwrap();
        status_tx.send(DaemonMessage::Heartbeat).unwrap();
        let bootstrap = IpcSender::<BootstrapMessage>::connect(endpoint.clone()).unwrap();
        bootstrap.send((config_tx, status_rx)).unwrap();
        assert_wait_ends(&endpoint);
        let deadline = Instant::now() + Duration::from_secs(5);
        while state.daemon_status == DaemonStatus::Starting && Instant::now() < deadline {
            state.poll_daemon();
        }
        assert_eq!(state.daemon_status, DaemonStatus::Running);
        assert!(matches!(
            config_rx.recv().unwrap(),
            ConfigMessage::InitialConfig(_)
        ));
        state.ipc_config_tx = None;
        state.stop_daemon().unwrap();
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
        let (_legacy_status_sender, legacy_status_receiver) =
            ipc_channel::ipc::channel::<DaemonMessage>().unwrap();
        state.ipc_status_rx = Some(legacy_status_receiver);
        queue_bootstrap(&mut state, (config_sender, status_receiver));

        state.poll_daemon();

        assert_eq!(state.daemon_status, DaemonStatus::Stopped);
        assert!(state.daemon.is_none());
        assert!(!state.ipc_healthy);
        assert!(state.ipc_config_tx.is_none());
        assert!(state.ipc_status_rx.is_none());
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
    fn pending_position_save_becomes_due_after_debounce() {
        let mut state = SharedState::new(Config::default(), false);

        state.pending_position_save = true;
        assert!(!state.position_save_due());

        state.last_save_attempt = Instant::now() - Duration::from_millis(AUTO_SAVE_DELAY_MS);
        assert!(state.position_save_due());
    }

    #[test]
    fn auto_save_off_keeps_position_changes_pending_for_manual_save() {
        let mut state = SharedState::new(Config::default(), false);
        state
            .config
            .get_active_profile_mut()
            .expect("default config should have an active profile")
            .thumbnail_auto_save_position = false;

        deliver_positions(&mut state, vec![sample_spatial_update()]);

        assert!(!state.settings_changed);
        assert!(state.has_unsaved_changes());
        assert!(!state.pending_position_save);
    }

    #[test]
    fn auto_save_on_schedules_a_deferred_position_save() {
        let mut state = SharedState::new(Config::default(), false);
        state
            .config
            .get_active_profile_mut()
            .expect("default config should have an active profile")
            .thumbnail_auto_save_position = true;
        state.last_save_attempt = Instant::now();

        deliver_positions(&mut state, vec![sample_spatial_update()]);

        assert!(!state.settings_changed);
        assert!(state.has_unsaved_changes());
        assert!(state.pending_position_save);
        assert!(!state.position_save_due());
    }

    #[test]
    fn position_auto_save_preserves_unreadable_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, b"{broken").unwrap();
        let mut state = SharedState::at_path(Config::default(), &path);
        state.config.profiles[0].thumbnail_auto_save_position = true;
        state
            .spatial_dirty_profiles
            .insert(state.config.global.selected_profile.clone());
        state.pending_position_save = true;
        state.last_save_attempt = Instant::now() - Duration::from_millis(AUTO_SAVE_DELAY_MS);

        state.flush_pending_position_save();

        assert_eq!(std::fs::read(&path).unwrap(), b"{broken");
        assert!(state.config_load_error.is_some());
        assert!(state.pending_position_save);
        Config::default().save_to(&path).unwrap();
        let repaired = std::fs::read(&path).unwrap();
        state.config.global.window_width = 999;
        state.last_save_attempt = Instant::now() - Duration::from_millis(AUTO_SAVE_DELAY_MS);
        state.flush_pending_position_save();
        assert_eq!(std::fs::read(&path).unwrap(), repaired);
        assert!(state.pending_position_save);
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
            assert!(state.spatial_dirty_profiles.is_empty());
            assert!(!state.pending_position_save);
            state.discard_changes().unwrap();
            assert_eq!(state.config.profiles[0].thumbnail_opacity, 75);
            assert_eq!(
                state.config.profiles[0].character_thumbnails["Character"].x,
                10
            );
            assert!(!state.has_unsaved_changes());

            state.config.profiles[0].thumbnail_opacity = 42;
            state.settings_changed = true;
            state.save_config(SaveMode::Explicit).unwrap();
            assert_eq!(
                Config::read_from(&state.config_path).unwrap().profiles[0].thumbnail_opacity,
                42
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
    fn unsaved_custom_source_alone_leaves_the_file_untouched() {
        let (dir, mut state) = position_test_state(true);
        // A field this version doesn't know makes any typed rewrite visible in the bytes.
        let path = dir.path().join("config.json");
        let mut json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        json["field_from_a_newer_version"] = true.into();
        std::fs::write(&path, serde_json::to_vec_pretty(&json).unwrap()).unwrap();
        let original = std::fs::read(&path).unwrap();
        // Refresh applied this rule without saving it, and its window was already open.
        state.config.profiles[0]
            .custom_windows
            .push(rule("Browser"));
        state.settings_changed = true;

        deliver_positions(
            &mut state,
            vec![spatial(SourceIdentity::custom("Browser"), 5)],
        );
        flush_positions(&mut state);

        assert!(
            std::fs::read(&path).unwrap() == original,
            "an automatic save with nothing to save rewrote the file"
        );
        assert_eq!(
            state.config.profiles[0].custom_source_thumbnails["Browser"].x,
            5
        );
        assert!(state.config_status_message.is_none());
        assert!(!state.pending_position_save);
        assert!(state.spatial_dirty_profiles.is_empty());
        assert!(state.has_unsaved_changes());
    }

    #[test]
    fn unsaved_custom_source_does_not_block_automatic_position_saves() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut config = Config::default();
        config.profiles[0].thumbnail_auto_save_position = true;
        config.profiles[0].custom_windows.push(rule("Saved"));
        config.save_to(&path).unwrap();
        let mut state = SharedState::at_path(config, &path);
        // Refresh applied this rule without saving it, and its window was already open.
        state.config.profiles[0]
            .custom_windows
            .push(rule("Browser"));
        state.settings_changed = true;

        deliver_positions(
            &mut state,
            vec![
                spatial(SourceIdentity::custom("Browser"), 5),
                spatial(SourceIdentity::custom("Saved"), 6),
            ],
        );
        flush_positions(&mut state);
        // A pilot that opens later must still save automatically.
        deliver_positions(&mut state, vec![spatial(SourceIdentity::eve("Bob"), 70)]);
        flush_positions(&mut state);

        let disk = Config::read_from(&path).unwrap();
        assert_eq!(disk.profiles[0].character_thumbnails["Bob"].x, 70);
        assert_eq!(disk.profiles[0].custom_source_thumbnails["Saved"].x, 6);
        // The draft rule and its geometry stay out of the file until an explicit save.
        assert!(
            !disk.profiles[0]
                .custom_source_thumbnails
                .contains_key("Browser")
        );
        assert_eq!(disk.profiles[0].custom_windows.len(), 1);
        assert_eq!(
            state.config.profiles[0].custom_source_thumbnails["Browser"].x,
            5
        );
        assert!(state.config_status_message.is_none());
        assert!(!state.pending_position_save);
        assert!(state.spatial_dirty_profiles.is_empty());
        assert!(state.has_unsaved_changes());

        // The explicit tray action still refuses to save geometry for an unsaved rule.
        assert!(state.save_thumbnail_positions().is_err());
        // Save & Apply persists the rule together with its geometry.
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
        assert!(!state.pending_position_save);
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
        assert!(state.spatial_dirty_profiles.is_empty());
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
        use crate::config::HotkeyBinding;
        type Edit = fn(&mut Config);
        let edits: [(&str, Edit); 2] = [
            ("appearance", |config| {
                config.profiles[0].thumbnail_opacity = 42;
            }),
            ("another profile's switch key", |config| {
                config.profiles[1].hotkey_profile_switch =
                    Some(HotkeyBinding::new(59, true, false, false, false));
            }),
        ];
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        for (name, edit) in edits {
            for refreshed in [false, true] {
                let config = two_profiles(true);
                let mut state = running_state(&config, &path);
                edit(&mut state.config);
                state.settings_changed = true;
                if refreshed {
                    // Tray Refresh runs the edit without saving it.
                    state.reload_daemon_config();
                    apply_config(&mut state);
                }
                let before = pid(&state);
                state.discard_changes().unwrap();
                assert!(pid(&state).is_some(), "{name}");
                assert_eq!(pid(&state) != before, refreshed, "{name}");
                assert_eq!(state.config.profiles, config.profiles, "{name}");
                assert!(!state.has_unsaved_changes());
                state.stop_daemon().unwrap();
            }
        }
    }

    #[test]
    fn discard_keeps_the_daemon_after_saved_moves_and_reverts_unsaved_ones() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let moves = vec![
            spatial(SourceIdentity::eve("Alice"), 70),
            spatial(SourceIdentity::custom("Browser"), 80),
            spatial(SourceIdentity::eve("New"), 90),
        ];
        let x = |config: &Config, name: &str| {
            config.profiles[0]
                .character_thumbnails
                .get(name)
                .map(|settings| settings.x)
        };

        let mut state = running_state(&two_profiles(true), &path);
        deliver_positions(&mut state, moves.clone());
        flush_positions(&mut state);
        let before = pid(&state);
        state.discard_changes().unwrap();
        assert_eq!(
            pid(&state),
            before,
            "saved moves match what the daemon runs"
        );
        assert_eq!(x(&state.config, "New"), Some(90));
        state.stop_daemon().unwrap();

        // With automatic saving off, the restart puts the previews back where they were saved.
        let mut state = running_state(&two_profiles(false), &path);
        deliver_positions(&mut state, moves);
        let before = pid(&state);
        state.discard_changes().unwrap();
        assert_ne!(pid(&state), before);
        assert_eq!(x(&state.config, "Alice"), Some(10));
        state.save_config(SaveMode::Explicit).unwrap();
        let disk = Config::read_from(&path).unwrap();
        assert_eq!((x(&disk, "Alice"), x(&disk, "New")), (Some(10), None));
        state.stop_daemon().unwrap();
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
    fn discard_leaves_stopped_starting_and_unreadable_cases_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let config = two_profiles(true);
        config.save_to(&path).unwrap();
        let mut state = SharedState::at_path(config.clone(), &path);
        state.config.profiles[0].thumbnail_opacity = 42;
        state.discard_changes().unwrap();
        assert!(
            state.daemon.is_none(),
            "Discard does not start a stopped daemon"
        );

        // A child that has not connected yet will be sent the reloaded settings.
        state.config.profiles[0].thumbnail_opacity = 42;
        state.start_daemon().unwrap();
        let before = pid(&state);
        state.discard_changes().unwrap();
        assert_eq!(pid(&state), before);
        assert!(state.pending_launch.is_some());

        apply_config(&mut state);
        let (sender, receiver) = mpsc::channel();
        state.daemon_status_rx = Some(receiver);
        state.config.profiles[0].thumbnail_opacity = 42;
        state.settings_changed = true;
        std::fs::write(&path, b"{broken").unwrap();
        assert!(state.discard_changes().is_err());
        assert_eq!(pid(&state), before);
        assert!(state.settings_changed);
        assert_eq!(state.config.profiles[0].thumbnail_opacity, 42);
        sender.send(DaemonMessage::Heartbeat).unwrap();
        state.stop_daemon().unwrap();
    }

    #[test]
    fn a_profile_change_that_cannot_be_saved_is_undone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let config = two_profiles(true);
        let mut state = running_state(&config, &path);
        let (sender, receiver) = mpsc::channel();
        state.daemon_status_rx = Some(receiver);
        let before = pid(&state);
        // The deletion of the active profile, as the dialog applies it.
        let delete_active = |state: &mut SharedState| {
            state.config.profiles.remove(0);
            state.config.global.selected_profile = "B".into();
        };

        std::fs::write(&path, b"{broken").unwrap();
        delete_active(&mut state);
        assert!(state.commit_profile_change(config.clone(), 0).is_err());
        assert_eq!(state.config.profiles, config.profiles);
        assert_eq!(state.config.global.selected_profile, "A");
        assert_eq!((state.selected_profile_idx, pid(&state)), (0, before));
        sender
            .send(DaemonMessage::PositionsChanged {
                updates: vec![spatial(SourceIdentity::eve("Alice"), 88)],
            })
            .unwrap();
        state.poll_daemon();
        assert_eq!(state.config.profiles[0].character_thumbnails["Alice"].x, 88);
        assert!(state.config.profiles[1].character_thumbnails.is_empty());

        // The new file can be visible although the save reported an error.
        state.config = config.clone();
        delete_active(&mut state);
        state.config.save_to(&path).unwrap();
        let error = state.commit_profile_change(config.clone(), 0).unwrap_err();
        assert!(format!("{error:#}").contains("differ from the ones shown"));
        assert_eq!(state.config.profiles, config.profiles);

        state.config_load_error = None;
        delete_active(&mut state);
        state.commit_profile_change(config, 0).unwrap();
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
    fn unsaved_moves_the_daemon_dropped_are_not_saved_later() {
        type Route = fn(&mut SharedState);
        let refresh: Route = SharedState::reload_daemon_config;
        let leave: Route = |state| assert!(state.switch_profile(1));
        let leave_and_return: Route = |state| {
            assert!(state.switch_profile(1));
            apply_config(state);
            assert!(state.switch_profile(0));
        };
        for auto_save in [false, true] {
            for route in [refresh, leave, leave_and_return] {
                for save in [SaveMode::Positions, SaveMode::Explicit] {
                    let dir = tempfile::tempdir().unwrap();
                    let path = dir.path().join("config.json");
                    let config = two_profiles(auto_save);
                    let mut state = running_state(&config, &path);
                    move_both(&mut state, 777);
                    assert_eq!(layout_x(&state.config), [777; 2]);

                    route(&mut state);
                    apply_config(&mut state);

                    let expected = if auto_save { [777; 2] } else { [10; 2] };
                    assert_eq!(layout_x(&state.config), expected);
                    if !auto_save {
                        assert!(!state.has_unsaved_changes());
                    }
                    state.persist_config(save).unwrap();
                    let disk = Config::read_from(&path).unwrap();
                    assert_eq!(layout_x(&disk), expected);

                    // The new layout can still be moved and saved.
                    if state.selected_profile_idx == 0 {
                        move_both(&mut state, 555);
                        state.persist_config(save).unwrap();
                        let disk = Config::read_from(&path).unwrap();
                        assert_eq!(layout_x(&disk), [555; 2]);
                    }
                    state.stop_daemon().unwrap();
                }
            }
        }
    }

    #[test]
    fn a_restart_drops_only_moves_and_keeps_unsaved_edits_and_new_pilots() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut config = two_profiles(false);
        config.profiles[0].character_thumbnails.insert(
            "Resized".into(),
            crate::common::types::CharacterSettings::new(1, 2, 300, 200),
        );
        let mut state = running_state(&config, &path);
        move_both(&mut state, 777);
        deliver_positions(&mut state, vec![spatial(SourceIdentity::eve("New"), 888)]);
        let profile = &mut state.config.profiles[0];
        profile.thumbnail_opacity = 42;
        let resized = profile.character_thumbnails.get_mut("Resized").unwrap();
        resized.dimensions = Dimensions::new(640, 360);
        state.settings_changed = true;

        // A start that fails keeps everything as it was.
        let before = state.config.clone();
        state.stop_daemon().unwrap();
        state.start_daemon().unwrap();
        let (tx, rx) = ipc_channel::ipc::channel::<ConfigMessage>().unwrap();
        drop(rx);
        state.ipc_config_tx = Some(tx);
        assert!(state.send_initial_config_to_daemon().is_err());
        assert_eq!(state.config.profiles, before.profiles);
        state.ipc_config_tx = None;
        state.stop_daemon().unwrap();

        state.start_daemon().unwrap();
        apply_config(&mut state);

        let mut expected = before.profiles.clone();
        expected[0].restore_saved_thumbnail_spatial(&{
            let mut saved = config.profiles[0].clone();
            saved.character_thumbnails.remove("Resized");
            saved
        });
        assert_eq!(state.config.profiles, expected);
        assert!(state.settings_changed && !state.spatial_dirty_profiles.is_empty());

        // Without a readable file the daemon keeps the layout in memory, and so do we.
        move_both(&mut state, 999);
        std::fs::write(&path, b"{broken").unwrap();
        state.replace_daemon();
        apply_config(&mut state);
        assert_eq!(layout_x(&state.config), [999; 2]);
        state.stop_daemon().unwrap();
    }

    fn alice(config: &Config) -> (i16, u16) {
        let settings = &config.profiles[0].character_thumbnails["Alice"];
        (settings.x, settings.dimensions.width)
    }

    fn resize_alice(state: &mut SharedState, width: u16) {
        let profile = &mut state.config.profiles[0];
        let settings = profile.character_thumbnails.get_mut("Alice").unwrap();
        settings.dimensions = Dimensions::new(width, 360);
        state.settings_changed = true;
    }

    #[test]
    fn a_preview_moved_on_screen_and_resized_in_the_editor_keeps_only_the_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut state = running_state(&two_profiles(false), &path);
        move_both(&mut state, 777);
        resize_alice(&mut state, 640);
        state.reload_daemon_config();
        apply_config(&mut state);
        assert_eq!(alice(&state.config), (10, 640));
        state.save_thumbnail_positions().unwrap();
        assert_eq!(alice(&Config::read_from(&path).unwrap()), (10, 640));

        // The reverse: resized on screen, and its position reset in the editor.
        let mut update = spatial(SourceIdentity::eve("Alice"), 10);
        update.dimensions = Dimensions::new(500, 300);
        deliver_positions(&mut state, vec![update]);
        let profile = &mut state.config.profiles[0];
        profile.character_thumbnails.get_mut("Alice").unwrap().x = 5;
        state.settings_changed = true;
        state.reload_daemon_config();
        apply_config(&mut state);
        assert_eq!(alice(&state.config), (5, 640));
        state.stop_daemon().unwrap();
    }

    #[test]
    fn moving_a_preview_keeps_a_size_edited_before_the_move() {
        for auto_save in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.json");
            let mut state = running_state(&two_profiles(auto_save), &path);
            resize_alice(&mut state, 640);
            move_both(&mut state, 777);
            assert_eq!(alice(&state.config), (777, 640));
            assert_eq!(layout_x(&state.config), [777; 2]);
            flush_positions(&mut state);

            // Only the move is saved by itself; the size still waits for Save & Apply.
            let saved_x = if auto_save { 777 } else { 10 };
            assert_eq!(alice(&Config::read_from(&path).unwrap()), (saved_x, 300));
            move_both(&mut state, 555);
            assert_eq!(alice(&state.config), (555, 640));
            state.save_config(SaveMode::Explicit).unwrap();
            assert_eq!(alice(&Config::read_from(&path).unwrap()), (555, 640));
            state.stop_daemon().unwrap();
        }
    }

    #[test]
    fn a_size_saved_with_the_positions_stays_saved_when_the_preview_is_moved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut state = running_state(&two_profiles(true), &path);
        resize_alice(&mut state, 640);
        state.save_thumbnail_positions().unwrap();
        move_both(&mut state, 777);
        flush_positions(&mut state);
        assert_eq!(alice(&Config::read_from(&path).unwrap()), (777, 640));
        state.stop_daemon().unwrap();
    }

    #[test]
    fn discarding_a_size_undoes_it_after_the_preview_was_moved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut state = running_state(&two_profiles(true), &path);
        let running = pid(&state);
        resize_alice(&mut state, 640);
        move_both(&mut state, 777);
        flush_positions(&mut state);
        assert!(state.has_unsaved_changes());
        state.discard_changes().unwrap();
        assert_eq!(alice(&state.config), (777, 300));
        assert_eq!(pid(&state), running, "nothing to restart for");
        state.stop_daemon().unwrap();
    }

    #[test]
    fn a_size_edited_from_automatic_can_be_discarded_after_a_refresh_and_a_move() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut config = two_profiles(true);
        let settings = config.profiles[0].character_thumbnails.get_mut("Alice");
        settings.unwrap().dimensions = Dimensions::new(0, 0);
        let mut state = running_state(&config, &path);
        resize_alice(&mut state, 640);
        state.reload_daemon_config();
        apply_config(&mut state);
        let mut update = spatial(SourceIdentity::eve("Alice"), 777);
        update.dimensions = Dimensions::new(640, 360);
        deliver_positions(&mut state, vec![update]);
        flush_positions(&mut state);
        assert_eq!(alice(&state.config), (777, 640));
        assert_eq!(alice(&Config::read_from(&path).unwrap()), (777, 0));
        state.discard_changes().unwrap();
        assert_eq!(alice(&state.config), (777, 0));
        state.stop_daemon().unwrap();
    }

    #[test]
    fn a_move_to_where_the_editor_already_has_the_preview_is_saved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut state = running_state(&two_profiles(true), &path);
        resize_alice(&mut state, 640);
        let edited = &mut state.config.profiles[0].character_thumbnails;
        edited.get_mut("Alice").unwrap().x = 777;
        let update = spatial(SourceIdentity::eve("Alice"), 777);
        deliver_positions(&mut state, vec![update]);
        flush_positions(&mut state);
        assert_eq!(alice(&state.config), (777, 640));
        assert_eq!(alice(&Config::read_from(&path).unwrap()), (777, 300));
        state.stop_daemon().unwrap();
    }

    #[test]
    fn reports_that_move_nothing_keep_edited_geometry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut config = two_profiles(false);
        let sizes = &mut config.profiles[0].character_thumbnails;
        let automatic = crate::common::types::CharacterSettings::new(10, 20, 0, 0);
        sizes.insert("Automatic".into(), automatic.clone());
        sizes.insert("Sized".into(), automatic);
        let mut state = running_state(&config, &path);
        resize_alice(&mut state, 640);
        let edited = &mut state.config.profiles[0].character_thumbnails;
        edited.get_mut("Alice").unwrap().x = 5;
        edited.get_mut("Sized").unwrap().dimensions = Dimensions::new(640, 360);

        // A client that starts reports the settings its preview was created with.
        let names = ["Alice", "Automatic", "Sized"];
        let updates = names.map(|name| spatial(SourceIdentity::eve(name), 10));
        deliver_positions(&mut state, updates.to_vec());
        assert_eq!(alice(&state.config), (5, 640));
        let thumbnails = &state.config.profiles[0].character_thumbnails;
        assert_eq!(thumbnails["Sized"].dimensions.width, 640);
        // An automatic size is filled in once it is known.
        assert_eq!(thumbnails["Automatic"].dimensions.width, 300);
        state.stop_daemon().unwrap();
    }

    #[test]
    fn moves_survive_until_a_new_daemon_is_up() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut state = running_state(&two_profiles(false), &path);
        move_both(&mut state, 777);
        for next_profile in [0, 1] {
            // This daemon gets its settings and then fails.
            assert!(state.switch_profile(next_profile));
            send_config(&mut state);
            state.stop_daemon().unwrap();
            assert_eq!(layout_x(&state.config), [777; 2]);
        }
        assert!(state.switch_profile(0));
        send_config(&mut state);
        assert_eq!(layout_x(&state.config), [777; 2]);
        // What the new daemon reports before it is up is on screen, so it stays.
        let mut update = spatial(SourceIdentity::eve("Alice"), 30);
        update.dimensions = Dimensions::new(320, 180);
        deliver_positions(&mut state, vec![update]);
        assert_eq!(layout_x(&state.config), [30, 777]);
        heartbeat(&mut state);
        assert_eq!(layout_x(&state.config), [30, 10]);
        assert_eq!(alice(&state.config), (30, 320));

        // Positions changed in the file by someone else are taken over like any saved ones.
        let mut disk = Config::read_from(&path).unwrap();
        for source in [
            SourceIdentity::eve("Alice"),
            SourceIdentity::custom("Browser"),
        ] {
            let size = Dimensions::new(300, 200);
            disk.profiles[0].update_thumbnail_spatial(&source, Position::new(50, 20), size);
        }
        disk.save_to(&path).unwrap();
        state.reload_daemon_config();
        apply_config(&mut state);
        assert_eq!(layout_x(&state.config), [50; 2]);
        state.stop_daemon().unwrap();
    }

    fn heartbeat(state: &mut SharedState) {
        let (sender, receiver) = mpsc::channel();
        state.daemon_status_rx = Some(receiver);
        sender.send(DaemonMessage::Heartbeat).unwrap();
        state.poll_daemon();
        assert_eq!(state.daemon_status, DaemonStatus::Running);
    }

    /// Moves were made under the last daemon, and the next one has its settings but isn't up.
    fn restarting_state(path: &std::path::Path) -> SharedState {
        let mut state = running_state(&two_profiles(false), path);
        move_both(&mut state, 777);
        state.reload_daemon_config();
        send_config(&mut state);
        state
    }

    #[test]
    fn positions_saved_while_a_daemon_starts_are_kept() {
        for save in [SaveMode::Positions, SaveMode::Explicit] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.json");
            let mut state = restarting_state(&path);
            resize_alice(&mut state, 640);
            state.save_config(save).unwrap();
            heartbeat(&mut state);
            assert_eq!(alice(&state.config), (777, 640));
            state.save_config(SaveMode::Explicit).unwrap();
            let disk = Config::read_from(&path).unwrap();
            assert_eq!((alice(&disk), layout_x(&disk)), ((777, 640), [777; 2]));
            state.stop_daemon().unwrap();
        }
    }

    #[test]
    fn moves_are_forgotten_although_the_file_is_unreadable_when_the_daemon_is_up() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut state = restarting_state(&path);
        let aside = dir.path().join("aside.json");
        std::fs::rename(&path, &aside).unwrap();
        heartbeat(&mut state);
        std::fs::rename(&aside, &path).unwrap();
        assert_eq!(layout_x(&state.config), [10; 2]);
        state.save_thumbnail_positions().unwrap();
        assert_eq!(layout_x(&Config::read_from(&path).unwrap()), [10; 2]);
        state.stop_daemon().unwrap();
    }

    #[test]
    fn moves_are_forgotten_although_auto_save_is_turned_on_while_the_daemon_starts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut state = restarting_state(&path);
        state.config.profiles[0].thumbnail_auto_save_position = true;
        state.settings_changed = true;
        // Automatic saves wait until the moves are gone.
        flush_positions(&mut state);
        assert_eq!(layout_x(&Config::read_from(&path).unwrap()), [10; 2]);
        heartbeat(&mut state);
        assert_eq!(layout_x(&state.config), [10; 2]);
        flush_positions(&mut state);
        assert_eq!(layout_x(&Config::read_from(&path).unwrap()), [10; 2]);

        // From then on they work.
        move_both(&mut state, 555);
        flush_positions(&mut state);
        assert_eq!(layout_x(&Config::read_from(&path).unwrap()), [555; 2]);
        state.stop_daemon().unwrap();
    }

    #[test]
    fn sizes_set_in_the_editor_are_saved_when_the_profile_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut state = running_state(&two_profiles(false), &path);
        move_both(&mut state, 777);
        resize_alice(&mut state, 640);
        for profile in [1, 0] {
            assert!(state.switch_profile(profile));
            apply_config(&mut state);
            assert_eq!(alice(&Config::read_from(&path).unwrap()), (10, 640));
            assert_eq!(alice(&state.config), (10, 640));
        }

        // Going back to the size the running daemon shows is an edit too.
        resize_alice(&mut state, 480);
        state.save_config(SaveMode::Implicit).unwrap();
        resize_alice(&mut state, 640);
        state.save_config(SaveMode::Implicit).unwrap();
        assert_eq!(alice(&Config::read_from(&path).unwrap()), (10, 640));
        state.stop_daemon().unwrap();
    }
}
