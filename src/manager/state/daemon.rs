use anyhow::{Context, Result};
use ipc_channel::IpcError;
use ipc_channel::ipc::{IpcOneShotServer, IpcSender};
use std::process::{Child, ExitStatus};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use tracing::{debug, error, info, warn};

use crate::common::constants::manager_ui::*;
use crate::common::ipc::{
    BootstrapMessage, ConfigMessage, DaemonMessage, SessionMemory, ThumbnailSpatialUpdate,
};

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
                    debug!("Daemon connected via IPC");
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

/// The memory that a stopped daemon left. Nothing else it still reported matters any more.
fn last_memory(messages: &mpsc::Receiver<DaemonMessage>) -> Option<SessionMemory> {
    // Ends when the thread that forwards the messages sees the daemon's side close.
    std::iter::from_fn(|| messages.recv_timeout(Duration::from_millis(100)).ok())
        .filter_map(|message| match message {
            DaemonMessage::SessionMemory(memory) => Some(memory),
            _ => None,
        })
        .last()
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
            // Until this is fixed, a new client can get the window id of a closed one.
            self.session_memory.characters.clear();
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
            debug!(pid, "Stopping daemon process");

            let config_tx = self.ipc_config_tx.take();
            let messages = self.daemon_status_rx.take();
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

            if status.success() {
                debug!(pid, "Daemon exited");
            } else {
                warn!(pid, %status, "The preview daemon did not stop cleanly");
            }
            if let Some(memory) = messages.and_then(|messages| last_memory(&messages)) {
                self.session_memory = memory;
            }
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
        debug!("Restart requested");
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
        info!("Restarting the previews to apply the settings");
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
                        debug!("Daemon detected custom source: {}", name);
                    } else {
                        debug!("Daemon detected character: {}", name);
                    }
                }
                // Sent after a shutdown request, when stop_daemon reads it.
                DaemonMessage::SessionMemory(_) => {}
                DaemonMessage::RequestProfileSwitch(name) => {
                    debug!("Daemon requested profile switch: {}", name);
                    profile_switch_request = Some(name);
                }
                DaemonMessage::Heartbeat => {
                    if self.daemon_status == DaemonStatus::Starting {
                        info!("Previews are running");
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
mod tests;
