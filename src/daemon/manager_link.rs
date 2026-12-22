//! Daemon side of the Manager IPC link, shared by the X11 and KWin preview backends.

use anyhow::{Context, Result};
use ipc_channel::ipc::{self, IpcReceiver, IpcSender};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::common::ipc::{BootstrapMessage, ConfigMessage, DaemonMessage, SessionMemory};
use crate::config::DaemonConfig;

/// How often the daemon tells the Manager it is alive.
pub(super) const HEARTBEAT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(3);

/// The connected Manager link and the startup configuration it sent.
pub(super) struct ManagerLink {
    /// Everything the Manager sends after the startup configuration. It is bridged from the
    /// start, so a slow backend startup can still see a `Shutdown`.
    pub control: mpsc::Receiver<DaemonControlMessage>,
    pub status_tx: IpcSender<DaemonMessage>,
    pub initial_config: DaemonConfig,
    /// What the previous daemon left for this one.
    pub memory: SessionMemory,
}

/// Manager control traffic, bridged from the blocking IPC receiver into tokio.
pub(super) enum DaemonControlMessage {
    Config(ConfigMessage),
    ManagerDisconnected,
}

/// Connect to the Manager's bootstrap server and give it the daemon's channels.
pub(super) fn connect(
    ipc_server_name: String,
) -> Result<(IpcReceiver<ConfigMessage>, IpcSender<DaemonMessage>)> {
    debug!("Connecting to IPC server: {}", ipc_server_name);
    let bootstrap_sender: IpcSender<BootstrapMessage> =
        IpcSender::connect(ipc_server_name).context("Failed to connect to IPC server")?;

    let (config_tx, config_rx) =
        ipc::channel::<ConfigMessage>().context("Failed to create config IPC channel")?;
    let (status_tx, status_rx) =
        ipc::channel::<DaemonMessage>().context("Failed to create status IPC channel")?;

    // Send the channels to the Manager
    bootstrap_sender
        .send((config_tx, status_rx))
        .context("Failed to send bootstrap message")?;

    Ok((config_rx, status_tx))
}

/// Wait for the startup configuration. Returns `None` when the Manager stops the daemon, or goes
/// away, before sending it.
pub(super) fn receive_config(
    config_rx: IpcReceiver<ConfigMessage>,
    status_tx: IpcSender<DaemonMessage>,
) -> Result<Option<ManagerLink>> {
    debug!("Waiting for initial configuration...");
    let (initial_config, memory) = match config_rx.recv() {
        Ok(ConfigMessage::InitialConfig(config, memory)) => (*config, memory),
        // The Manager stops a child it could not configure, or goes away while it starts.
        // Neither is a daemon failure; a message that cannot be decoded is.
        Ok(ConfigMessage::Shutdown) => {
            debug!("Manager stopped the daemon before sending its configuration");
            return Ok(None);
        }
        Err(ipc_channel::IpcError::Disconnected) => {
            info!("Manager disconnected before sending the initial configuration");
            return Ok(None);
        }
        Err(error) => {
            return Err(error).context("Failed to receive initial configuration");
        }
    };
    debug!("Received initial configuration");

    Ok(Some(ManagerLink {
        control: forward_commands(config_rx),
        status_tx,
        initial_config,
        memory,
    }))
}

/// Bridge the blocking IPC receiver into a tokio channel on its own thread.
///
/// The channel reports `ManagerDisconnected` when the Manager's end closes without a
/// `Shutdown`, and closes after forwarding a `Shutdown`.
pub(super) fn forward_commands(
    config_rx: IpcReceiver<ConfigMessage>,
) -> mpsc::Receiver<DaemonControlMessage> {
    let (control_tx, control_rx) = mpsc::channel(1);

    std::thread::spawn(move || {
        while let Ok(msg) = config_rx.recv() {
            let is_shutdown = matches!(msg, ConfigMessage::Shutdown);
            if control_tx
                .blocking_send(DaemonControlMessage::Config(msg))
                .is_err()
            {
                return; // Main loop already ended
            }
            if is_shutdown {
                return; // Intentional shutdown; the main loop will exit cleanly.
            }
        }

        warn!(
            "IPC Config channel closed - Manager process likely terminated. Shutting down daemon."
        );
        let _ = control_tx.blocking_send(DaemonControlMessage::ManagerDisconnected);
    });

    control_rx
}
