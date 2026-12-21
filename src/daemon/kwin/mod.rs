//! KWin preview backend (prototype, Plasma 6 Wayland sessions only).
//!
//! KWin draws the previews inside a QML script that this module generates and loads.
//! The daemon keeps every decision; the script reports windows and applies scenes.
//! See `docs/kwin-previews-plan.md`.

mod bridge;
mod model;
mod protocol;
mod script;
mod xwayland;

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use futures_lite::StreamExt;
use ipc_channel::ipc::IpcSender;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{mpsc, watch};
use tracing::{debug, error, info, warn};
use zbus::Connection;
use zbus::fdo::{DBusProxy, NameOwnerChangedStream};
use zbus::names::{BusName, OwnedUniqueName};

use crate::common::ipc::{ConfigMessage, DaemonMessage, ThumbnailSpatialUpdate};
use crate::config::DaemonConfig;
use crate::input::backend::FocusGate;
use crate::input::listener::{CycleCommand, TimestampedCommand};

use super::hotkeys::{self, HotkeyGroups};
use super::manager_link::{self, DaemonControlMessage, ManagerLink};
use bridge::{Bridge, BridgeEvent};
use model::Model;
use protocol::{Command, ScriptEvent};
use script::ScriptLoader;

/// Selects the preview backend for this prototype; there is no profile setting yet.
const BACKEND_ENV: &str = "EPM_PREVIEW_BACKEND";
/// Sets a preview frame-rate cap, for measurements. 0, the default, means uncapped.
///
/// A cap has to recreate each thumbnail's source on every tick, and KWin (6.8.4, and
/// master in December 2026) leaks two signal connections per source until the client
/// closes: about 14 kB/s per preview at 30 fps. See `WindowThumbnailSource::getOrCreate`.
const FPS_ENV: &str = "EPM_KWIN_PREVIEW_FPS";
const DEFAULT_PREVIEW_FPS: u32 = 0;
const KWIN_SERVICE: &str = "org.kde.KWin";
/// How long a freshly loaded script has to call `Hello`.
const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
/// Limit for one D-Bus call. A hung KWin must not block the loop until the Manager misses
/// its heartbeats (15 s); a reload makes at most two calls that time out.
const CALL_TIMEOUT: Duration = Duration::from_secs(5);
/// Script loads to try after a KWin restart before giving up.
const MAX_RELOAD_ATTEMPTS: u32 = 6;
/// Scenes awaiting `sceneApplied`, kept only to log round-trip times.
const MAX_PENDING_SCENES: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RequestedBackend {
    X11,
    KWin,
}

/// Read `EPM_PREVIEW_BACKEND`. Unset or unknown values mean X11.
pub(super) fn requested_backend() -> RequestedBackend {
    let value = std::env::var(BACKEND_ENV).ok();
    let backend = parse_backend(value.as_deref());
    if let Some(value) = value.as_deref()
        && backend == RequestedBackend::X11
        && !value.eq_ignore_ascii_case("x11")
    {
        warn!(value, "Unknown {BACKEND_ENV} value; using X11");
    }
    backend
}

/// The preview frame-rate cap: `EPM_KWIN_PREVIEW_FPS`, or uncapped.
fn preview_fps() -> u32 {
    let value = std::env::var(FPS_ENV).ok();
    match value.as_deref().map(str::parse::<u32>) {
        None => DEFAULT_PREVIEW_FPS,
        Some(Ok(0)) => 0,
        Some(Ok(fps)) => {
            warn!(fps, "{FPS_ENV} is set: a preview cap leaks memory in KWin");
            fps
        }
        Some(Err(_)) => {
            warn!(
                value,
                "Invalid {FPS_ENV} value; using {DEFAULT_PREVIEW_FPS}"
            );
            DEFAULT_PREVIEW_FPS
        }
    }
}

fn parse_backend(value: Option<&str>) -> RequestedBackend {
    match value {
        Some(value) if value.eq_ignore_ascii_case("kwin") => RequestedBackend::KWin,
        _ => RequestedBackend::X11,
    }
}

/// A running KWin backend: bus connection, loaded script and source model.
pub(super) struct KwinSession {
    conn: Connection,
    dbus: DBusProxy<'static>,
    scripts: ScriptLoader,
    events: mpsc::Receiver<BridgeEvent>,
    owner_changes: NameOwnerChangedStream,
    /// Current owner of `org.kde.KWin`; scenes are addressed to it.
    kwin: Option<OwnedUniqueName>,
    scene_tx: watch::Sender<String>,
    seq: u64,
    pending: VecDeque<(u64, Instant)>,
    model: Model,
    /// Previews of the last published scene, to skip publishing unchanged ones.
    last_previews: Option<Vec<protocol::PreviewScene>>,
    /// Whether a source is active, shared with the hotkey listener so it can hand keys
    /// back to other applications.
    source_focused: Arc<AtomicBool>,
    /// When to load the script again unless it says `Hello` first; set after a KWin restart.
    reload_at: Option<Instant>,
    reload_attempts: u32,
}

/// Check the session, connect to KWin and start the script.
///
/// Fails, after cleaning up, when this is not a Plasma Wayland session or the script does
/// not call `Hello` in time; the caller then falls back to X11.
pub(super) async fn start(config: &DaemonConfig) -> Result<KwinSession> {
    let session_type = std::env::var("XDG_SESSION_TYPE").unwrap_or_default();
    if session_type != "wayland" {
        bail!("not a Wayland session (XDG_SESSION_TYPE={session_type:?})");
    }

    let conn = zbus::connection::Builder::session()
        .context("cannot find the session bus")?
        .method_timeout(CALL_TIMEOUT)
        .build()
        .await
        .context("cannot connect to the session bus")?;
    let dbus = DBusProxy::new(&conn)
        .await
        .context("cannot create a proxy for the bus daemon")?;
    let kwin = dbus
        .get_name_owner(BusName::try_from(KWIN_SERVICE)?)
        .await
        .context("KWin is not on the session bus")?;
    log_kwin_version(&conn).await;

    let (events_tx, events) = mpsc::channel(256);
    let ignored_pids = ignored_pids(&dbus, &kwin).await;
    let model = Model::new(config.clone(), preview_fps(), ignored_pids);
    let (scene_tx, scene_rx) = watch::channel(model.scene(0).to_json());
    conn.object_server()
        .at(bridge::OBJECT_PATH, Bridge::new(events_tx, scene_rx))
        .await
        .context("cannot serve the KWin bridge object")?;
    // Subscribe before loading, so a KWin restart during startup is not missed.
    let owner_changes = dbus
        .receive_name_owner_changed_with_args(&[(0, KWIN_SERVICE)])
        .await
        .context("cannot watch KWin's bus name")?;

    let service = conn
        .unique_name()
        .context("session bus connection has no unique name")?
        .to_string();
    let scripts = ScriptLoader::new(&conn, service).await?;

    let mut session = KwinSession {
        conn,
        dbus,
        scripts,
        events,
        owner_changes,
        kwin: Some(kwin),
        scene_tx,
        seq: 0,
        pending: VecDeque::new(),
        model,
        last_previews: None,
        source_focused: Arc::default(),
        reload_at: None,
        reload_attempts: 0,
    };
    if let Err(error) = session.load_and_greet().await {
        session.scripts.unload().await;
        return Err(error);
    }
    Ok(session)
}

/// Run the KWin backend until the Manager shuts it down, then unload the script.
pub(super) async fn run(mut session: KwinSession, link: ManagerLink) -> Result<()> {
    let result = session.event_loop(link).await;
    session.scripts.unload().await;
    result
}

impl KwinSession {
    /// Load the script and wait for its `Hello`.
    async fn load_and_greet(&mut self) -> Result<()> {
        self.scripts.load().await?;
        let started = Instant::now();
        let deadline = tokio::time::sleep(HELLO_TIMEOUT);
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                () = &mut deadline => bail!(
                    "the KWin script did not start within {}s; check `journalctl --user -b -g eve-preview-manager`",
                    HELLO_TIMEOUT.as_secs()
                ),
                event = self.events.recv() => match event {
                    Some(BridgeEvent::Hello(hello)) => {
                        info!(
                            elapsed_ms = started.elapsed().as_millis(),
                            windows = hello.windows.len(),
                            "KWin script started"
                        );
                        self.model.set_scale(xwayland::scale(hello.scale));
                        self.model.replace_windows(hello.windows, hello.active.as_deref());
                        self.publish_scene().await;
                        return Ok(());
                    }
                    Some(BridgeEvent::Event(event)) => {
                        debug!(?event, "Ignoring KWin script event before Hello");
                    }
                    None => bail!("KWin bridge closed during startup"),
                },
            }
        }
    }

    async fn event_loop(&mut self, link: ManagerLink) -> Result<()> {
        let ManagerLink {
            config_rx,
            status_tx,
            initial_config,
        } = link;
        let mut control = manager_link::spawn_config_bridge(config_rx);
        let mut heartbeat = tokio::time::interval(manager_link::HEARTBEAT_INTERVAL);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        self.update_focus_flag();
        let mut hotkeys = hotkeys::setup(
            &initial_config,
            FocusGate::Flag(Arc::clone(&self.source_focused)),
        );

        // The X11 path ignores this legacy signal too; unhandled, it would end the daemon.
        let mut sigusr1 =
            signal(SignalKind::user_defined1()).context("Failed to register SIGUSR1 handler")?;

        info!("KWin preview backend running");
        // Sources first seen while the script started.
        send_positions(&status_tx, self.model.take_updates());
        loop {
            let focus_deadline = self.model.next_deadline();
            let reload_at = self.reload_at;
            tokio::select! {
                biased;

                msg = control.recv() => match msg {
                    None | Some(DaemonControlMessage::ManagerDisconnected) => {
                        info!("Manager IPC disconnected - shutting down daemon");
                        return Ok(());
                    }
                    Some(DaemonControlMessage::Config(ConfigMessage::Shutdown)) => {
                        info!("Graceful shutdown requested by Manager");
                        return Ok(());
                    }
                    Some(DaemonControlMessage::Config(ConfigMessage::InitialConfig(_))) => {
                        bail!("Received InitialConfig after daemon initialization");
                    }
                    Some(DaemonControlMessage::Config(ConfigMessage::ThumbnailMoves { updates })) => {
                        debug!(update_count = updates.len(), "Received thumbnail move batch");
                        if self.model.apply_moves(&updates) {
                            self.publish_scene().await;
                        }
                    }
                },

                _ = heartbeat.tick() => {
                    if let Err(e) = status_tx.send(DaemonMessage::Heartbeat) {
                        error!(error = %e, "Failed to send heartbeat to Manager");
                    }
                }

                _ = sigusr1.recv() => {
                    info!("SIGUSR1 received; configuration changes require a Manager-driven daemon restart");
                    let _ = status_tx.send(DaemonMessage::Status(
                        "SIGUSR1 ignored: use Save & Apply to reload configuration".to_string(),
                    ));
                }

                Some(TimestampedCommand { command, .. }) = hotkeys.rx.recv() => {
                    self.handle_hotkey(&command, &hotkeys.groups, &initial_config, &status_tx)
                        .await;
                }

                Some(change) = self.owner_changes.next() => {
                    self.handle_owner_change(&change).await;
                }

                () = sleep_until(reload_at) => {
                    if self.reload_attempts >= MAX_RELOAD_ATTEMPTS {
                        bail!("the KWin script did not start after {MAX_RELOAD_ATTEMPTS} attempts");
                    }
                    warn!("The KWin script has not started; loading it again");
                    self.reload_script().await;
                }

                () = sleep_until(focus_deadline) => {
                    if self.model.expire_focus_loss(Instant::now()) {
                        self.publish_scene().await;
                    }
                }

                Some(event) = self.events.recv() => {
                    self.handle_bridge_event(event, &status_tx).await;
                }
            }
        }
    }

    async fn handle_owner_change(&mut self, change: &zbus::fdo::NameOwnerChanged) {
        let Ok(args) = change.args() else {
            warn!("Unreadable NameOwnerChanged signal for KWin");
            return;
        };
        match args.new_owner().as_ref() {
            Some(owner) => {
                info!(owner = %owner, "KWin appeared on the session bus; reloading the script");
                let owner: OwnedUniqueName = owner.to_owned().into();
                self.model
                    .set_ignored_pids(ignored_pids(&self.dbus, &owner).await);
                self.kwin = Some(owner);
                self.reload_attempts = 0;
                self.reload_script().await;
            }
            None => {
                warn!("KWin left the session bus; waiting for it to return");
                self.kwin = None;
                self.reload_at = None;
            }
        }
    }

    /// Load the script after a KWin restart, which lost it. KWin owns its bus name before
    /// its scripting interface is ready, so this repeats until `Hello` arrives through the
    /// normal event path.
    async fn reload_script(&mut self) {
        self.reload_attempts += 1;
        if let Err(error) = self.scripts.load().await {
            warn!(
                error = format!("{error:#}"),
                attempt = self.reload_attempts,
                "Failed to reload the KWin script"
            );
        }
        self.reload_at = Some(Instant::now() + HELLO_TIMEOUT);
    }

    async fn handle_bridge_event(
        &mut self,
        event: BridgeEvent,
        status_tx: &IpcSender<DaemonMessage>,
    ) {
        self.dispatch_bridge_event(event, status_tx).await;
        self.update_focus_flag();
        send_positions(status_tx, self.model.take_updates());
    }

    fn update_focus_flag(&self) {
        self.source_focused
            .store(self.model.source_focused(), Ordering::Relaxed);
    }

    async fn handle_hotkey(
        &mut self,
        command: &CycleCommand,
        groups: &HotkeyGroups,
        config: &DaemonConfig,
        status_tx: &IpcSender<DaemonMessage>,
    ) {
        // The X11 listener already checked the shared flag; evdev has no focus check.
        if config.profile.hotkey_require_eve_focus && !self.model.source_focused() {
            info!(?command, "Hotkey ignored: no tracked source is active");
            return;
        }
        debug!(?command, "Received hotkey command");
        if let CycleCommand::ProfileHotkey(binding) = command {
            hotkeys::request_profile_switch(config, binding, status_tx);
            return;
        }
        if let Some(command) = self.model.hotkey(command, groups) {
            self.send_commands(&[command]).await;
        }
        // Skip marks and the previews toggle change the scene.
        self.publish_scene().await;
    }

    async fn dispatch_bridge_event(
        &mut self,
        event: BridgeEvent,
        status_tx: &IpcSender<DaemonMessage>,
    ) {
        match event {
            BridgeEvent::Hello(hello) => {
                info!(windows = hello.windows.len(), "KWin script (re)started");
                self.reload_at = None;
                self.model.set_scale(xwayland::scale(hello.scale));
                self.model
                    .replace_windows(hello.windows, hello.active.as_deref());
                // A restarted script has no scene yet, even if nothing changed here.
                self.last_previews = None;
            }
            BridgeEvent::Event(ScriptEvent::WindowAdded { window })
            | BridgeEvent::Event(ScriptEvent::WindowChanged { window }) => {
                self.model.upsert(window);
            }
            BridgeEvent::Event(ScriptEvent::WindowRemoved { id }) => {
                self.model.remove(&id);
            }
            BridgeEvent::Event(ScriptEvent::Activated { id }) => {
                self.model.set_active(id.as_deref(), Instant::now());
            }
            BridgeEvent::Event(ScriptEvent::Click { id, button }) => {
                if let Some(command) = self.model.click(&id, button) {
                    self.send_commands(&[command]).await;
                }
                return; // The scene follows the activation KWin reports back.
            }
            BridgeEvent::Event(ScriptEvent::ActivateDone { id }) => {
                self.model.activation_done(&id);
                return; // Only the cycle position changed.
            }
            BridgeEvent::Event(ScriptEvent::ScaleChanged { scale }) => {
                self.model.set_scale(xwayland::scale(scale));
            }
            BridgeEvent::Event(ScriptEvent::DragEnd { id, x, y }) => {
                if let Some(update) = self.model.drag_end(&id, x, y) {
                    send_positions(status_tx, vec![update]);
                }
            }
            BridgeEvent::Event(ScriptEvent::SceneApplied { seq }) => {
                if let Some(index) = self.pending.iter().position(|(s, _)| *s == seq) {
                    let (_, sent) = self.pending.remove(index).expect("index is in range");
                    debug!(
                        seq,
                        round_trip_us = sent.elapsed().as_micros(),
                        "KWin script applied scene"
                    );
                }
                // Older scenes were superseded; the script ignores them.
                self.pending.retain(|(s, _)| *s > seq);
                return;
            }
        }
        self.publish_scene().await;
    }

    /// Bump the sequence number and push the scene to the script.
    async fn publish_scene(&mut self) {
        let scene = self.model.scene(self.seq + 1);
        if self.last_previews.as_ref() == Some(&scene.previews) {
            return; // Nothing visible changed.
        }
        self.seq = scene.seq;
        let json = scene.to_json();
        self.last_previews = Some(scene.previews);
        self.scene_tx.send_replace(json.clone());

        let Some(kwin) = &self.kwin else {
            return; // The script fetches the latest scene with Hello once KWin is back.
        };
        if let Err(error) = bridge::emit_scene(&self.conn, kwin, &json).await {
            warn!(error = %error, "Failed to send a scene to the KWin script");
            return;
        }
        if self.pending.len() == MAX_PENDING_SCENES {
            self.pending.pop_front();
        }
        self.pending.push_back((self.seq, Instant::now()));
    }

    async fn send_commands(&mut self, commands: &[Command]) {
        let Some(kwin) = &self.kwin else {
            debug!("KWin is away; dropping script commands");
            self.model.cancel_activation();
            return;
        };
        let json = protocol::commands_json(commands);
        if let Err(error) = bridge::emit_commands(&self.conn, kwin, &json).await {
            warn!(error = %error, "Failed to send commands to the KWin script");
            self.model.cancel_activation();
        }
    }
}

/// Report changed positions to the Manager, which saves them or offers to.
fn send_positions(status_tx: &IpcSender<DaemonMessage>, updates: Vec<ThumbnailSpatialUpdate>) {
    if updates.is_empty() {
        return;
    }
    let update_count = updates.len();
    if let Err(error) = status_tx.send(DaemonMessage::PositionsChanged { updates }) {
        warn!(error = %error, update_count, "Failed to send thumbnail positions");
    }
}

/// Sleep until `deadline`, or forever when there is none.
async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
        None => std::future::pending().await,
    }
}

/// Processes whose windows are never sources: this daemon, the Manager that started it,
/// and KWin, which owns the script's own preview windows.
async fn ignored_pids(dbus: &DBusProxy<'_>, kwin: &OwnedUniqueName) -> HashSet<i64> {
    let mut pids = HashSet::from([
        i64::from(std::process::id()),
        i64::from(std::os::unix::process::parent_id()),
    ]);
    match dbus
        .get_connection_unix_process_id(BusName::Unique(kwin.as_ref()))
        .await
    {
        Ok(pid) => {
            pids.insert(i64::from(pid));
        }
        Err(error) => warn!(error = %error, "Could not read KWin's process id"),
    }
    pids
}

/// Log the running KWin version from its support information. Best effort.
async fn log_kwin_version(conn: &Connection) {
    let reply = conn
        .call_method(
            Some(KWIN_SERVICE),
            "/KWin",
            Some("org.kde.KWin"),
            "supportInformation",
            &(),
        )
        .await;
    let version = reply
        .ok()
        .and_then(|message| message.body().deserialize::<String>().ok())
        .and_then(|info| {
            info.lines()
                .find_map(|line| line.strip_prefix("KWin version: ").map(str::to_owned))
        });
    match version {
        Some(version) => info!(version = %version, "Connected to KWin"),
        None => warn!("Could not read the KWin version"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_defaults_to_x11() {
        assert_eq!(parse_backend(None), RequestedBackend::X11);
        assert_eq!(parse_backend(Some("")), RequestedBackend::X11);
        assert_eq!(parse_backend(Some("x11")), RequestedBackend::X11);
        assert_eq!(parse_backend(Some("wayland")), RequestedBackend::X11);
    }

    #[test]
    fn backend_kwin_is_case_insensitive() {
        assert_eq!(parse_backend(Some("kwin")), RequestedBackend::KWin);
        assert_eq!(parse_backend(Some("KWin")), RequestedBackend::KWin);
    }
}
