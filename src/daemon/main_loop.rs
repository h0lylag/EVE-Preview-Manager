//! Daemon main loop and runtime initialization

use anyhow::{Context, Result};
use std::collections::HashMap;
use std::os::fd::AsFd;
use tokio::io::unix::AsyncFd;
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};
use x11rb::connection::Connection;
use x11rb::protocol::damage::ConnectionExt as DamageExt;
use x11rb::protocol::xproto::*;

use crate::common::constants::eve;
use crate::common::ipc::{BootstrapMessage, ConfigMessage, DaemonMessage, SessionMemory};
use crate::common::types::SourceIdentity;
use crate::config::{DaemonConfig, HotkeyBackendType, HotkeyBinding};
use crate::input::listener::{
    AllowedWindows, CycleDirection, HotkeyCommand, Shortcut, TimestampedCommand,
    report_input_problem,
};
use crate::input::{evdev_backend, x11_backend};
use crate::x11::{AppContext, CachedAtoms};
use ipc_channel::ipc::{self, IpcReceiver, IpcSender};

use super::activation::{self, ActivationOrigin};
use super::cycle_state::{CycleActivation, CycleState};
use super::dispatcher::{EventContext, handle_event};
use super::font;
use super::group_drag::GroupDragState;
use super::session_state::SessionState;
use super::source_registry::SourceRegistry;
use super::thumbnail::Thumbnail;

use std::collections::HashSet;
use x11rb::rust_connection::RustConnection;

/// The tracked source with the keyboard focus, decided once for each shortcut: it tells whether
/// the shortcut applies at all, and which client one for the current client acts on.
///
/// The real focus decides, as it does for switching clients and for the X11 shortcut listener.
/// `_NET_ACTIVE_WINDOW` can lag behind it, so that only counts while no window has the focus or
/// it can't be read.
fn focused_source(
    ctx: &AppContext<'_>,
    thumbnails: &HashMap<Window, Thumbnail<'_>>,
    sources: &SourceRegistry,
) -> Option<Window> {
    use super::focus::FocusOwner;

    match super::focus::observe(ctx, thumbnails, sources).map(|observation| observation.owner) {
        Ok(FocusOwner::Root | FocusOwner::None) => {}
        Ok(owner) => return owner.source(),
        Err(error) => debug!(%error, "Focus unresolved for a shortcut; using the active window"),
    }
    let active_window = crate::x11::get_active_window(ctx.conn, ctx.screen, ctx.atoms)
        .inspect_err(|error| error!(%error, "Failed to check the active window"))
        .ok()
        .flatten()?;
    super::focus::resolve_window(ctx, thumbnails, Some(sources), active_window)
        .ok()
        .and_then(FocusOwner::source)
}

enum DaemonControlMessage {
    Config(ConfigMessage),
    ManagerDisconnected,
}

fn initialize_thumbnail_borders(ctx: &mut EventContext<'_, '_>) {
    for (window, thumbnail) in ctx.eve_clients.iter_mut() {
        // Observed focus is reconciled on entry to the event loop.
        if !thumbnail.state.is_minimized() {
            thumbnail.state = crate::common::types::ThumbnailState::Normal { focused: false };
        }
        let skipped = ctx
            .cycle_state
            .is_skipped(thumbnail.effective_source_identity().as_ref());
        if let Err(error) = thumbnail.border(ctx.display_config, false, skipped, ctx.font_renderer)
        {
            warn!(window, character = %thumbnail.character_name, %error, "Failed to draw initial border");
        }
    }
}

/// Subscribe to window discovery on the root, then add the pointer events.
///
/// X lets only one client select ButtonPress on a window, and a refused request changes
/// nothing. Asking for it together with SUBSTRUCTURE_NOTIFY would let another client's root
/// ButtonPress (a window manager's, or a second EPM) silently cost every later window.
fn select_root_events(conn: &RustConnection, root: Window) -> Result<()> {
    use x11rb::errors::ReplyError;
    use x11rb::protocol::ErrorKind;

    let select = |mask: EventMask| -> Result<(), ReplyError> {
        conn.change_window_attributes(root, &ChangeWindowAttributesAux::new().event_mask(mask))?
            .check()
    };
    let discovery = EventMask::SUBSTRUCTURE_NOTIFY;
    select(discovery).context("Failed to subscribe to window creation on the root window")?;

    let shared_pointer = EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION;
    match select(discovery | shared_pointer | EventMask::BUTTON_PRESS) {
        Ok(()) => Ok(()),
        Err(ReplyError::X11Error(error)) if error.error_kind == ErrorKind::Access => {
            warn!(
                "Another X client holds root button presses; clicks that reach the root \
                 instead of a preview are ignored"
            );
            select(discovery | shared_pointer)
                .context("Failed to select root pointer release and motion events")
        }
        Err(error) => Err(error).context("Failed to select root pointer events"),
    }
}

fn initialize_x11() -> Result<(
    RustConnection,
    usize,
    CachedAtoms,
    crate::x11::CachedFormats,
    crate::x11::CompositorState,
)> {
    // Initial screen metrics are required for auto-scaling thumbnails.
    let (conn, screen_num) = x11rb::connect(None)
        .context("Failed to connect to X11 server. Is DISPLAY set correctly?")?;

    let screen = &conn.setup().roots[screen_num];
    debug!(
        screen = screen_num,
        width = screen.width_in_pixels,
        height = screen.height_in_pixels,
        "Connected to X11 server"
    );

    // Pre-cache atoms once at startup
    let atoms = CachedAtoms::new(&conn).context("Failed to cache X11 atoms at startup")?;

    conn.damage_query_version(1, 1)
        .context("Failed to query DAMAGE extension version. Is DAMAGE extension available?")?;

    select_root_events(&conn, screen.root)?;
    // Root focus events replace idle polling at root/None, so this subscription is required.
    super::focus::select_root_focus_changes(&conn)?;

    // Pre-cache picture formats
    let formats = crate::x11::CachedFormats::new(&conn, screen)
        .context("Failed to cache picture formats at startup")?;
    debug!("Picture formats cached");

    // Translucent previews show their alpha only while a compositor runs; follow it so starting
    // or stopping one (picom, a KWin X11 suspend) takes effect without a restart.
    let compositor = crate::x11::CompositorState::new(&conn, screen_num)
        .context("Failed to read the compositing manager selection")?;
    if let Err(error) = compositor.watch(&conn, screen.root) {
        warn!(error = ?error, "Cannot follow the compositing manager; using the state at startup");
    }

    // Note: Font renderer initialization is deferred until after config load
    // as it depends on user-configured font settings.

    Ok((conn, screen_num, atoms, formats, compositor))
}

/// The shortcuts of the profile. Of two with the same keys, evdev uses the first and X11 the last.
fn shortcuts(daemon_config: &DaemonConfig) -> Vec<Shortcut> {
    let profile = &daemon_config.profile;
    let mut shortcuts = Vec::new();
    let mut add = |binding: Option<&HotkeyBinding>, command: HotkeyCommand| {
        shortcuts.extend(binding.map(|binding| Shortcut {
            binding: binding.clone(),
            command,
        }));
    };

    use CycleDirection::{Backward, Forward};
    for group in &profile.cycle_groups {
        for (binding, direction) in [
            (&group.hotkey_forward, Forward),
            (&group.hotkey_backward, Backward),
        ] {
            let name = group.name.clone();
            add(
                binding.as_ref(),
                HotkeyCommand::CycleGroup { name, direction },
            );
        }
    }
    let unidentified_forward = &profile.hotkey_logged_out_unidentified_cycle_forward;
    let unidentified_backward = &profile.hotkey_logged_out_unidentified_cycle_backward;
    add(
        unidentified_forward.as_ref(),
        HotkeyCommand::CycleUnidentified(Forward),
    );
    add(
        unidentified_backward.as_ref(),
        HotkeyCommand::CycleUnidentified(Backward),
    );
    add(
        profile.hotkey_toggle_skip.as_ref(),
        HotkeyCommand::ToggleSkip,
    );
    add(
        profile.hotkey_toggle_previews.as_ref(),
        HotkeyCommand::TogglePreviews,
    );

    // Characters have their shortcut in or outside a cycle group. Sources with the same shortcut
    // take turns.
    let characters = profile
        .character_hotkeys
        .iter()
        .map(|(name, binding)| (binding, SourceIdentity::eve(name.clone())));
    let custom_sources = profile.custom_windows.iter().filter_map(|rule| {
        let binding = rule.hotkey.as_ref()?;
        Some((binding, SourceIdentity::custom(rule.alias.clone())))
    });
    let sources: Vec<_> = characters.chain(custom_sources).collect();
    for (binding, _) in &sources {
        let sharing = sources.iter().filter(|(other, _)| other == binding);
        add(
            Some(binding),
            HotkeyCommand::ActivateSources(sharing.map(|(_, source)| source.clone()).collect()),
        );
    }

    for (binding, name) in &daemon_config.profile_hotkeys {
        add(Some(binding), HotkeyCommand::SwitchProfile(name.clone()));
    }
    shortcuts
}

/// Start listening for the profile's shortcuts. A problem costs the shortcuts, not the previews.
fn listen_for_shortcuts(
    daemon_config: &DaemonConfig,
    allowed_windows: AllowedWindows,
    status_tx: &IpcSender<DaemonMessage>,
) -> mpsc::Receiver<TimestampedCommand> {
    let (sender, receiver) = mpsc::channel(32);
    let profile = &daemon_config.profile;
    let shortcuts = shortcuts(daemon_config);
    if shortcuts.is_empty() {
        info!("No hotkeys configured - hotkey support disabled");
        return receiver;
    }
    match profile.hotkey_backend {
        HotkeyBackendType::X11 => x11_backend::spawn(
            sender,
            shortcuts,
            profile.hotkey_require_eve_focus,
            allowed_windows,
            status_tx.clone(),
        ),
        HotkeyBackendType::Evdev => {
            info!("Using evdev hotkey backend (requires input group membership)");
            let device = profile.hotkey_input_device.as_deref();
            if let Err(e) = evdev_backend::spawn(sender, shortcuts, device, status_tx) {
                evdev_backend::print_permission_error();
                report_input_problem(status_tx, format!("Shortcuts are not working: {e:#}"));
            }
        }
    }
    receiver
}

/// Tell the shortcut listener on which windows the focus counts as being on a tracked source: the
/// source itself, its window manager frame and its preview.
fn sync_allowed_windows(ctx: &EventContext<'_, '_>, allowed_windows: &AllowedWindows) {
    let mut windows: HashSet<Window> = ctx.sources.windows().collect();
    for thumbnail in ctx.eve_clients.values() {
        windows.extend([thumbnail.window(), thumbnail.src()]);
        windows.extend(thumbnail.parent());
    }
    let screens = &ctx.app_ctx.conn.setup().roots;
    windows.retain(|window| *window > 1 && screens.iter().all(|screen| screen.root != *window));

    let unchanged = allowed_windows
        .read()
        .is_ok_and(|current| *current == windows);
    if !unchanged && let Ok(mut current) = allowed_windows.write() {
        *current = windows;
        debug!("Allowed windows set updated");
    }
}

/// Pass the Manager's commands on to the event loop, because an IPC receiver can only block.
fn forward_commands(config_rx: IpcReceiver<ConfigMessage>) -> mpsc::Receiver<DaemonControlMessage> {
    let (sender, receiver) = mpsc::channel(1);
    std::thread::spawn(move || {
        while let Ok(message) = config_rx.recv() {
            let is_shutdown = matches!(message, ConfigMessage::Shutdown);
            let delivered = sender.blocking_send(DaemonControlMessage::Config(message));
            if delivered.is_err() || is_shutdown {
                return;
            }
        }
        warn!(
            "IPC Config channel closed - Manager process likely terminated. Shutting down daemon."
        );
        let _ = sender.blocking_send(DaemonControlMessage::ManagerDisconnected);
    });
    receiver
}

async fn run_event_loop(
    ctx: &mut EventContext<'_, '_>,
    mut hotkeys: mpsc::Receiver<TimestampedCommand>,
    mut sigusr1: tokio::signal::unix::Signal,
    config_rx: IpcReceiver<ConfigMessage>,
    allowed_windows: AllowedWindows,
) -> Result<()> {
    debug!("Daemon running (async)");
    let conn = ctx.app_ctx.conn;
    let mut commands = forward_commands(config_rx);

    // Wrap X11 connection in AsyncFd for async polling
    // This allows us to wake up exactly when X11 has data, without busy polling
    #[allow(unsafe_code)] // Required by AsyncFd::register.
    // SAFETY: x11rb keeps the socket open for the connection's lifetime, and the BorrowedFd ties
    // x11_fd to that borrow, so the fd stays open and unchanged for as long as x11_fd exists.
    let x11_fd = unsafe { AsyncFd::register(conn.stream().as_fd()) }
        .map_err(std::io::Error::from)
        .context("Failed to create AsyncFd for X11 connection")?;

    // Heartbeat timer (3s interval) - skip missed ticks to prevent backlog
    let mut heartbeat_interval = tokio::time::interval(std::time::Duration::from_secs(3));
    heartbeat_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // One timer services activation probes, timeout, and visibility hysteresis.
    let focus_timer = tokio::time::sleep(tokio::time::Duration::from_secs(86400));
    tokio::pin!(focus_timer);
    let mut armed_deadline = None;
    let mut reconcile_startup = true;

    loop {
        // Service due focus work before draining: its synchronous focus queries can move
        // newly arrived events into x11rb's queue, where socket readiness cannot see them.
        if reconcile_startup
            || activation::next_deadline(ctx.session_state)
                .is_some_and(|deadline| std::time::Instant::now() >= deadline)
        {
            activation::reconcile(ctx, std::time::Instant::now());
            reconcile_startup = false;
        }

        // Bound each batch so continuous damage/input cannot starve focus deadlines.
        let mut batch_full = true;
        for _ in 0..256 {
            let Some(event) = conn
                .poll_for_event()
                .context("Failed to poll for X11 event")?
            else {
                batch_full = false;
                break;
            };
            let _ = handle_event(ctx, event)
                .inspect_err(|err| error!(error = ?err, "Event handling error"));
        }
        let _ = conn.flush();

        sync_allowed_windows(ctx, &allowed_windows);

        let deadline = activation::next_deadline(ctx.session_state);
        if deadline != armed_deadline {
            if let Some(deadline) = deadline {
                focus_timer
                    .as_mut()
                    .reset(tokio::time::Instant::from_std(deadline));
            }
            armed_deadline = deadline;
        }

        tokio::select! {
            biased;

            // 1. Service due focus work (HIGHEST PRIORITY)
            // Precedes another hotkey, even under sustained input.
            () = &mut focus_timer, if armed_deadline.is_some() => { continue; }

            // 2. Handle Manager IPC commands
            // Control is rare and cheap; it precedes input so sustained hotkeys or X traffic cannot
            // starve shutdown.
            msg = commands.recv() => {
                let Some(msg) = msg else {
                    info!("IPC bridge closed - shutting down daemon");
                    return Ok(());
                };

                match msg {
                    DaemonControlMessage::ManagerDisconnected => {
                        info!("Manager IPC disconnected - shutting down daemon");
                        return Ok(());
                    }
                    DaemonControlMessage::Config(ConfigMessage::Shutdown) => {
                        info!("Graceful shutdown requested by Manager");
                        let memory = SessionMemory {
                            characters: ctx.sources.remembered_characters(),
                            skipped: ctx.cycle_state.skipped().clone(),
                        };
                        if let Err(error) = ctx.status_tx.send(DaemonMessage::SessionMemory(memory)) {
                            warn!(%error, "Failed to leave the session's state for the next daemon");
                        }
                        return Ok(());
                    }
                    DaemonControlMessage::Config(ConfigMessage::InitialConfig(..)) => {
                        return Err(anyhow::anyhow!(
                            "Received InitialConfig after daemon initialization"
                        ));
                    }
                }
            }

            // 3. Send Heartbeat (due once per interval; must not be starved by input)
            _ = heartbeat_interval.tick() => {
                for thumbnail in ctx.eve_clients.values_mut() {
                    thumbnail.report_damage_metrics();
                }
                if let Err(e) = ctx.status_tx.send(DaemonMessage::Heartbeat) {
                    error!(error = %e, "Failed to send heartbeat to Manager");
                    // If we can't send heartbeat, manager might be dead.
                    // We'll let the IPC config channel failure handle termination.
                }
            }

            // 4. Handle legacy SIGUSR1 notifications
            _ = sigusr1.recv() => {
                info!("SIGUSR1 received; configuration changes require a Manager-driven daemon restart");
                let _ = ctx.status_tx.send(DaemonMessage::Status(
                    "SIGUSR1 ignored: use Save & Apply to reload configuration".to_string(),
                ));
            }

            // 5. Handle Hotkey Commands
            // Checked before X11 events to minimize latency and prevent XWayland grab conflicts
            Some(hotkey) = hotkeys.recv() => handle_hotkey(ctx, hotkey),

            // 6. Handle X11 Events
            // Wait for X11 connection to be readable (meaning an event is available)
            // This is level-triggered
            ready = x11_fd.readable() => {
                match ready {
                     Ok(mut guard) => {
                         // IMPORTANT: We must clear the readiness state, otherwise readable()
                         // will return immediately again in the next loop iteration, causing 100% CPU usage.
                         guard.clear_ready();
                     }
                     Err(e) => {
                         error!(error = ?e, "Failed to poll X11 fd readiness");
                     }
                }
                // Continue to top of loop to process events
                continue;
            }

            // x11rb may already hold events after the socket becomes empty.
            () = tokio::task::yield_now(), if batch_full => {}

        }
    }
}

pub async fn run_daemon(ipc_server_name: String) -> Result<()> {
    // 1. Initialize X11 connection and resources
    let (conn, screen_num, atoms, formats, compositor) =
        initialize_x11().context("Failed to initialize X11")?;
    let app_ctx = AppContext {
        conn: &conn,
        screen: &conn.setup().roots[screen_num],
        atoms: &atoms,
        formats: &formats,
        compositor: &compositor,
    };

    // 2. Setup IPC and get initial config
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

    // The Manager can only say that the daemon failed; this tells it why.
    let failure_tx = status_tx.clone();
    let result = run_connected(&app_ctx, config_rx, status_tx).await;
    if let Err(error) = &result {
        let _ = failure_tx.send(DaemonMessage::Error(format!(
            "The daemon failed: {error:#}"
        )));
    }
    result
}

/// Everything after the Manager has the daemon's channels.
async fn run_connected(
    app_ctx: &AppContext<'_>,
    config_rx: IpcReceiver<ConfigMessage>,
    status_tx: IpcSender<DaemonMessage>,
) -> Result<()> {
    debug!("Waiting for initial configuration...");
    let (mut daemon_config, memory) = match config_rx.recv() {
        Ok(ConfigMessage::InitialConfig(config, memory)) => (*config, memory),
        // The Manager stops a child it could not configure, or goes away while it starts.
        // Neither is a daemon failure; a message that cannot be decoded is.
        Ok(ConfigMessage::Shutdown) => {
            info!("Manager stopped the daemon before sending its configuration");
            return Ok(());
        }
        Err(ipc_channel::IpcError::Disconnected) => {
            info!("Manager disconnected before sending the initial configuration");
            return Ok(());
        }
        Err(error) => {
            return Err(error).context("Failed to receive initial configuration");
        }
    };
    debug!("Received initial configuration");

    let mut cycle_state = CycleState::new(&daemon_config.profile)?;
    cycle_state.restore_skipped(memory.skipped);
    let display_config = daemon_config.build_display_config();
    let sigusr1 = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::user_defined1())
        .context("Failed to register SIGUSR1 handler")?;

    let allowed_windows = AllowedWindows::default();
    let hotkeys = listen_for_shortcuts(&daemon_config, allowed_windows.clone(), &status_tx);

    let font_renderer = font::FontRenderer::resolve_from_config(
        app_ctx.conn,
        &daemon_config.profile.thumbnail_text_font,
        daemon_config.profile.thumbnail_text_size as f32,
    )
    .context("Failed to initialize font renderer")?;
    info!(
        size = daemon_config.profile.thumbnail_text_size,
        font = %daemon_config.profile.thumbnail_text_font,
        "Font renderer initialized"
    );

    let mut ctx = EventContext {
        app_ctx,
        daemon_config: &mut daemon_config,
        eve_clients: &mut HashMap::new(),
        session_state: &mut SessionState::new(),
        cycle_state: &mut cycle_state,
        sources: &mut SourceRegistry::default(),
        group_drag_state: &mut GroupDragState::default(),
        status_tx: &status_tx,
        font_renderer: &font_renderer,
        display_config: &display_config,
    };
    super::window_detection::scan_eve_windows(&mut ctx, &memory.characters)
        .context("Failed to get initial list of tracked source windows")?;
    initialize_thumbnail_borders(&mut ctx);

    run_event_loop(&mut ctx, hotkeys, sigusr1, config_rx, allowed_windows).await
}

/// Act on a shortcut, if shortcuts apply where the focus is now.
fn handle_hotkey(ctx: &mut EventContext<'_, '_>, hotkey: TimestampedCommand) {
    let TimestampedCommand { command, timestamp } = hotkey;
    let focused = focused_source(ctx.app_ctx, ctx.eve_clients, ctx.sources);
    // Shortcuts must not fire while the user types in another application, such as Discord.
    if focused.is_none() && ctx.daemon_config.profile.hotkey_require_eve_focus {
        info!("Hotkey ignored: no tracked source window has the focus");
        return;
    }
    debug!(?command, "Received hotkey command");

    let Some((window, identity)) = handle_command(ctx, &command, focused) else {
        return;
    };
    let display_name = identity
        .as_ref()
        .map(|identity| identity.name.as_str())
        .filter(|name| !name.is_empty())
        .unwrap_or(eve::LOGGED_OUT_DISPLAY_NAME);
    info!(window, source = %display_name, "Activating window via hotkey");
    activation::begin(
        ctx,
        window,
        identity.as_ref(),
        timestamp,
        ActivationOrigin::Hotkey,
    );
}

/// Carry out a command, or return the source it switches to.
fn handle_command(
    ctx: &mut EventContext<'_, '_>,
    command: &HotkeyCommand,
    focused: Option<Window>,
) -> Option<CycleActivation> {
    // Commands that do not switch windows return early, so None means that a switch found none.
    let target = match command {
        HotkeyCommand::CycleGroup { name, direction } => {
            ctx.cycle_state.cycle_group(ctx.sources, name, *direction)
        }
        HotkeyCommand::CycleUnidentified(direction) => {
            ctx.cycle_state.cycle_unidentified(ctx.sources, *direction)
        }
        HotkeyCommand::ActivateSources(sharing) => {
            ctx.cycle_state.activate_next_of(ctx.sources, sharing)
        }
        HotkeyCommand::SwitchProfile(name) => {
            info!(target_profile = %name, "Requesting profile switch via IPC");
            if let Err(e) = ctx
                .status_tx
                .send(DaemonMessage::RequestProfileSwitch(name.clone()))
            {
                error!(error = %e, "Failed to send profile switch request to Manager");
            }
            return None;
        }
        HotkeyCommand::ToggleSkip => {
            let Some(window) = activation::current_client(ctx.session_state, focused) else {
                warn!("Cannot toggle skip: No tracked window focused");
                return None;
            };
            // Remembered identity remains usable even when logged-out cycling is disabled.
            let Some(identity) = ctx
                .sources
                .effective_identity(window)
                .filter(|identity| !identity.name.is_empty())
            else {
                warn!("Cannot toggle skip: Focused window has no source identity");
                return None;
            };
            let is_skipped = ctx.cycle_state.toggle_skip(&identity);
            info!(identity = ?identity, skipped = is_skipped, "Toggled skip status");

            if let Some(thumbnail) = ctx.eve_clients.get_mut(&window) {
                let focused = thumbnail.state.is_focused();
                if let Err(e) =
                    thumbnail.border(ctx.display_config, focused, is_skipped, ctx.font_renderer)
                {
                    warn!(identity = ?identity, error = %e, "Failed to update border after toggle skip");
                }
            }
            return None;
        }
        HotkeyCommand::TogglePreviews => {
            if let Err(error) = super::handlers::input::cancel_group_drag(ctx, None) {
                warn!(%error, "Failed to restore group drag before the preview toggle");
            }
            super::handlers::state::toggle_previews(ctx);
            return None;
        }
    };
    if target.is_none() {
        warn!("No window to activate via hotkey");
    }
    target
}

#[cfg(test)]
mod tests;
