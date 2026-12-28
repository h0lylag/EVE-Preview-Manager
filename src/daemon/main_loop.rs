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
use crate::common::ipc::{BootstrapMessage, ConfigMessage, DaemonMessage};
use crate::common::types::SourceIdentity;
use crate::config::DaemonConfig;
use crate::config::profile::{LoggedOutUnidentifiedCycleMode, Profile};
use crate::input::listener::{self, CycleCommand, TimestampedCommand};
use crate::x11::{AppContext, CachedAtoms};
use ipc_channel::ipc::{self, IpcReceiver, IpcSender};

use super::activation::{self, ActivationOrigin};
use super::cycle_state::{CycleActivation, CycleState, LoggedOutCycling};
use super::dispatcher::{EventContext, handle_event};
use super::font;
use super::group_drag::GroupDragState;
use super::session_state::SessionState;
use super::source_registry::SourceRegistry;
use super::thumbnail::Thumbnail;

use std::collections::HashSet;
use std::thread::JoinHandle;
use x11rb::rust_connection::RustConnection;

use crate::input::backend::AllowedWindows;

/// The sources that share a shortcut, which takes turns between them.
type HotkeyGroups = HashMap<crate::config::HotkeyBinding, Vec<SourceIdentity>>;

struct HotkeyResources {
    #[allow(dead_code)]
    handle: Option<Vec<JoinHandle<()>>>,
    rx: mpsc::Receiver<TimestampedCommand>,
    groups: HotkeyGroups,
}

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

fn initialize_cycle_state(profile: &Profile) -> Result<CycleState> {
    profile
        .validate_cycle_group_names()
        .map_err(anyhow::Error::msg)?;
    Ok(CycleState::new(profile.cycle_groups.clone()))
}

fn cycle_hotkeys(profile: &Profile) -> Vec<(CycleCommand, crate::config::HotkeyBinding)> {
    let mut cycle_hotkeys: Vec<(CycleCommand, crate::config::HotkeyBinding)> = profile
        .cycle_groups
        .iter()
        .flat_map(|g| {
            let mut hotkeys = Vec::new();
            if let Some(fwd) = &g.hotkey_forward {
                hotkeys.push((CycleCommand::Forward(g.name.clone()), fwd.clone()));
            }
            if let Some(bwd) = &g.hotkey_backward {
                hotkeys.push((CycleCommand::Backward(g.name.clone()), bwd.clone()));
            }
            hotkeys
        })
        .collect();

    if let Some(fwd) = &profile.hotkey_logged_out_unidentified_cycle_forward {
        cycle_hotkeys.push((CycleCommand::LoggedOutUnidentifiedForward, fwd.clone()));
    }
    if let Some(bwd) = &profile.hotkey_logged_out_unidentified_cycle_backward {
        cycle_hotkeys.push((CycleCommand::LoggedOutUnidentifiedBackward, bwd.clone()));
    }

    cycle_hotkeys
}

fn setup_hotkeys(
    daemon_config: &DaemonConfig,
    allowed_windows: AllowedWindows,
    status_tx: &IpcSender<DaemonMessage>,
) -> HotkeyResources {
    // Create channel for hotkey thread → main loop
    let (hotkey_tx, hotkey_rx) = mpsc::channel(32);

    // Build direct-source hotkey listener list from all EVE character hotkeys.
    // This ensures detached characters still have their hotkeys registered.
    let mut source_hotkeys: Vec<_> = daemon_config
        .profile
        .character_hotkeys
        .values()
        .cloned()
        .collect();

    let profile_hotkeys: Vec<_> = daemon_config.profile_hotkeys.keys().cloned().collect();

    // Group typed sources by hotkey binding so one key can rotate through every
    // EVE character or custom source assigned to it.
    let mut hotkey_groups = HotkeyGroups::new();

    // Iterate over ALL defined character hotkeys, not just those in the cycle group.
    // This allows characters outside the cycle group to still be activated via hotkey.
    for (char_name, binding) in &daemon_config.profile.character_hotkeys {
        hotkey_groups
            .entry(binding.clone())
            .or_default()
            .push(SourceIdentity::eve(char_name.clone()));
    }

    // Include Custom Source hotkeys in the groups
    for rule in &daemon_config.profile.custom_windows {
        if let Some(binding) = &rule.hotkey {
            hotkey_groups
                .entry(binding.clone())
                .or_default()
                .push(SourceIdentity::custom(rule.alias.clone()));

            source_hotkeys.push(binding.clone());
        }
    }

    debug!(
        unique_hotkeys = hotkey_groups.len(),
        cycle_groups = daemon_config.profile.cycle_groups.len(),
        "Built direct-source hotkey groups"
    );

    // Debug: log each hotkey group
    for (binding, sources) in &hotkey_groups {
        debug!(
            binding = %binding.display_name(),
            sources = ?sources,
            "Hotkey group registered"
        );
    }

    // Spawn hotkey listener (start if any hotkeys configured: cycle or direct-source)
    let cycle_hotkeys = cycle_hotkeys(&daemon_config.profile);

    let has_cycle_keys = !cycle_hotkeys.is_empty();
    let has_direct_source_hotkeys = !source_hotkeys.is_empty();
    let _has_profile_hotkeys = !profile_hotkeys.is_empty();
    let has_profile_hotkeys = !profile_hotkeys.is_empty();
    let has_skip_key = daemon_config.profile.hotkey_toggle_skip.is_some();
    let has_toggle_previews_key = daemon_config.profile.hotkey_toggle_previews.is_some();

    let hotkey_handle = if has_cycle_keys
        || has_direct_source_hotkeys
        || has_profile_hotkeys
        || has_skip_key
        || has_toggle_previews_key
    {
        // Select backend based on functionality
        use crate::config::HotkeyBackendType;
        use crate::input::backend::{HotkeyBackend, HotkeyConfiguration};

        let hotkey_config = HotkeyConfiguration {
            cycle_hotkeys,
            character_hotkeys: source_hotkeys.clone(),
            profile_hotkeys: profile_hotkeys.clone(),
            toggle_skip_key: daemon_config.profile.hotkey_toggle_skip.clone(),
            toggle_previews_key: daemon_config.profile.hotkey_toggle_previews.clone(),
        };

        match daemon_config.profile.hotkey_backend {
            HotkeyBackendType::X11 => {
                debug!("Using X11 hotkey backend");
                match crate::input::x11_backend::X11Backend::spawn(
                    hotkey_tx,
                    hotkey_config,
                    daemon_config.profile.hotkey_input_device.clone(),
                    daemon_config.profile.hotkey_require_eve_focus,
                    allowed_windows.clone(),
                    status_tx.clone(),
                ) {
                    Ok(handle) => {
                        debug!(
                            enabled = true,
                            backend = "x11",
                            has_cycle_keys = has_cycle_keys,
                            has_direct_source_hotkeys = has_direct_source_hotkeys,
                            has_profile_hotkeys = has_profile_hotkeys,
                            has_skip_key = has_skip_key,
                            has_toggle_previews_key = has_toggle_previews_key,
                            "Hotkey support enabled"
                        );
                        Some(handle)
                    }
                    Err(e) => {
                        listener::report_input_problem(
                            status_tx,
                            format!("Shortcuts are not working: {e:#}"),
                        );
                        None
                    }
                }
            }
            HotkeyBackendType::Evdev => {
                info!("Using evdev hotkey backend (requires input group membership)");
                // Without a device the backend has nothing to read, so access doesn't matter.
                if daemon_config.profile.hotkey_input_device.is_some()
                    && !crate::input::evdev_backend::EvdevBackend::is_available()
                {
                    listener::print_permission_error();
                    listener::report_input_problem(
                        status_tx,
                        "Shortcuts are not working: input devices cannot be read".to_string(),
                    );
                    None
                } else {
                    match crate::input::evdev_backend::EvdevBackend::spawn(
                        hotkey_tx,
                        hotkey_config,
                        daemon_config.profile.hotkey_input_device.clone(),
                        daemon_config.profile.hotkey_require_eve_focus,
                        allowed_windows.clone(),
                        status_tx.clone(),
                    ) {
                        Ok(handle) => {
                            debug!(
                                enabled = true,
                                backend = "evdev",
                                has_cycle_keys = has_cycle_keys,
                                has_direct_source_hotkeys = has_direct_source_hotkeys,
                                has_profile_hotkeys = has_profile_hotkeys,
                                has_skip_key = has_skip_key,
                                has_toggle_previews_key = has_toggle_previews_key,
                                "Hotkey support enabled"
                            );
                            Some(handle)
                        }
                        Err(e) => {
                            listener::print_permission_error();
                            listener::report_input_problem(
                                status_tx,
                                format!("Shortcuts are not working: {e:#}"),
                            );
                            None
                        }
                    }
                }
            }
        }
    } else {
        info!("No hotkeys configured - hotkey support disabled");
        None
    };

    HotkeyResources {
        handle: hotkey_handle,
        rx: hotkey_rx,
        groups: hotkey_groups,
    }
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
    mut hotkeys: HotkeyResources,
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
                        return Ok(());
                    }
                    DaemonControlMessage::Config(ConfigMessage::InitialConfig(_)) => {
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
            Some(hotkey) = hotkeys.rx.recv() => handle_hotkey(ctx, hotkey, &hotkeys.groups),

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
    let mut daemon_config = match config_rx.recv() {
        Ok(ConfigMessage::InitialConfig(config)) => *config,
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

    let mut cycle_state = initialize_cycle_state(&daemon_config.profile)?;
    let display_config = daemon_config.build_display_config();
    let sigusr1 = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::user_defined1())
        .context("Failed to register SIGUSR1 handler")?;

    let allowed_windows = AllowedWindows::default();
    let hotkeys = setup_hotkeys(&daemon_config, allowed_windows.clone(), &status_tx);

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
    super::window_detection::scan_eve_windows(&mut ctx)
        .context("Failed to get initial list of tracked source windows")?;
    initialize_thumbnail_borders(&mut ctx);

    run_event_loop(&mut ctx, hotkeys, sigusr1, config_rx, allowed_windows).await
}

/// Act on a shortcut, if shortcuts apply where the focus is now.
fn handle_hotkey(
    ctx: &mut EventContext<'_, '_>,
    hotkey: TimestampedCommand,
    groups: &HotkeyGroups,
) {
    let TimestampedCommand { command, timestamp } = hotkey;
    let focused = focused_source(ctx.app_ctx, ctx.eve_clients, ctx.sources);
    // Shortcuts must not fire while the user types in another application, such as Discord.
    if focused.is_none() && ctx.daemon_config.profile.hotkey_require_eve_focus {
        info!("Hotkey ignored: no tracked source window has the focus");
        return;
    }
    debug!(?command, "Received hotkey command");

    let Some((window, identity)) = handle_cycle_command(ctx, &command, focused, groups) else {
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

fn handle_cycle_command(
    ctx: &mut EventContext<'_, '_>,
    command: &CycleCommand,
    focused: Option<Window>,
    hotkey_groups: &HotkeyGroups,
) -> Option<CycleActivation> {
    let logged_out = if ctx.daemon_config.profile.hotkey_logged_out_cycle {
        LoggedOutCycling::IncludeRemembered
    } else {
        LoggedOutCycling::LiveOnly
    };
    let append_unidentified = ctx
        .daemon_config
        .profile
        .hotkey_logged_out_unidentified_cycle_mode
        == LoggedOutUnidentifiedCycleMode::AppendToGroups;

    // Commands that do not switch windows return early, so None means that a switch found none.
    let target = match command {
        CycleCommand::Forward(group) => {
            if append_unidentified {
                ctx.cycle_state.cycle_forward_with_unidentified(
                    ctx.sources,
                    group,
                    logged_out,
                    ctx.daemon_config.profile.hotkey_cycle_reset_index,
                )
            } else {
                ctx.cycle_state.cycle_forward(
                    ctx.sources,
                    group,
                    logged_out,
                    ctx.daemon_config.profile.hotkey_cycle_reset_index,
                )
            }
        }
        CycleCommand::Backward(group) => {
            if append_unidentified {
                ctx.cycle_state.cycle_backward_with_unidentified(
                    ctx.sources,
                    group,
                    logged_out,
                    ctx.daemon_config.profile.hotkey_cycle_reset_index,
                )
            } else {
                ctx.cycle_state.cycle_backward(
                    ctx.sources,
                    group,
                    logged_out,
                    ctx.daemon_config.profile.hotkey_cycle_reset_index,
                )
            }
        }
        CycleCommand::LoggedOutUnidentifiedForward => ctx
            .cycle_state
            .cycle_unidentified_logged_out_forward(ctx.sources),
        CycleCommand::LoggedOutUnidentifiedBackward => ctx
            .cycle_state
            .cycle_unidentified_logged_out_backward(ctx.sources),
        CycleCommand::CharacterHotkey(binding) => {
            debug!(binding = %binding.display_name(), "Received direct-source hotkey command");

            // Find the group of typed sources sharing this hotkey.
            if let Some(source_group) = hotkey_groups.get(binding) {
                debug!(
                    binding = %binding.display_name(),
                    group = ?source_group,
                    "Found hotkey group"
                );

                // Delegate logic to CycleState
                ctx.cycle_state
                    .activate_next_in_group(ctx.sources, source_group, logged_out)
            } else {
                warn!(
                    binding = %binding.display_name(),
                    available_groups = hotkey_groups.len(),
                    "Direct-source hotkey binding not found in groups - this shouldn't happen!"
                );
                None
            }
        }
        CycleCommand::ProfileHotkey(binding) => {
            info!(binding = %binding.display_name(), "Received profile switch hotkey");

            if let Some(profile_name) = ctx.daemon_config.profile_hotkeys.get(binding) {
                info!(target_profile = %profile_name, "Requesting profile switch via IPC");
                if let Err(e) = ctx
                    .status_tx
                    .send(DaemonMessage::RequestProfileSwitch(profile_name.clone()))
                {
                    error!(error = %e, "Failed to send profile switch request to Manager");
                }
            }
            return None;
        }
        CycleCommand::ToggleSkip => {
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
        CycleCommand::TogglePreviews => {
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
mod tests {
    //! Run display tests serially on isolated Xvfb with EPM_X11_TESTS=1 and an outer timeout.
    use super::*;
    use crate::common::types::{Dimensions, PreviewMode};
    use crate::config::profile::{CycleSlot, Profile};
    use crate::daemon::font::FontRenderer;
    use crate::daemon::source_registry::TrackedSource;
    use crate::x11::CachedFormats;
    use x11rb::wrapper::ConnectionExt as _;

    /// What setting up evdev shortcuts on `device` tells the Manager. The result does not depend
    /// on whether this machine lets the test read its input devices.
    fn evdev_setup_error(device: Option<&str>) -> Option<String> {
        let profile = Profile {
            hotkey_backend: crate::config::HotkeyBackendType::Evdev,
            hotkey_input_device: device.map(String::from),
            hotkey_toggle_skip: Some(crate::config::HotkeyBinding::new(
                59, false, false, false, false,
            )),
            ..Profile::default()
        };
        let config = DaemonConfig {
            profile,
            profile_hotkeys: HashMap::new(),
            runtime_hidden: false,
        };
        let (status_tx, status_rx) = ipc::channel().unwrap();
        let hotkeys = setup_hotkeys(&config, Default::default(), &status_tx);
        assert!(hotkeys.handle.is_none_or(|threads| threads.is_empty()));
        match status_rx.try_recv() {
            Ok(DaemonMessage::Error(message)) => Some(message),
            _ => None,
        }
    }

    #[test]
    fn an_input_device_that_is_gone_is_reported_to_the_manager() {
        let message = evdev_setup_error(Some("no-such-device-event-kbd"))
            .expect("the Manager should be told");
        assert!(
            message.starts_with("Shortcuts are not working: "),
            "{message}"
        );
    }

    #[test]
    fn choosing_no_input_device_is_not_reported_as_a_problem() {
        assert_eq!(evdev_setup_error(None), None);
    }

    #[test]
    fn unidentified_hotkeys_are_registered_in_both_modes() {
        use crate::config::HotkeyBinding;
        for mode in [
            LoggedOutUnidentifiedCycleMode::SeparateHotkeys,
            LoggedOutUnidentifiedCycleMode::AppendToGroups,
        ] {
            let mut profile = Profile {
                hotkey_logged_out_unidentified_cycle_mode: mode,
                hotkey_logged_out_unidentified_cycle_forward: Some(HotkeyBinding::new(
                    16, false, false, false, false,
                )),
                hotkey_logged_out_unidentified_cycle_backward: Some(HotkeyBinding::new(
                    17, false, false, false, false,
                )),
                ..Profile::default()
            };
            profile.cycle_groups[0].hotkey_forward =
                Some(HotkeyBinding::new(18, false, false, false, false));
            let keys = cycle_hotkeys(&profile);
            assert_eq!(keys.len(), 3);
            assert!(
                matches!(&keys[0].0, CycleCommand::Forward(name) if name == &profile.cycle_groups[0].name)
            );
            assert!(matches!(
                keys[1].0,
                CycleCommand::LoggedOutUnidentifiedForward
            ));
            assert_eq!(
                Some(&keys[1].1),
                profile
                    .hotkey_logged_out_unidentified_cycle_forward
                    .as_ref()
            );
            assert!(matches!(
                keys[2].0,
                CycleCommand::LoggedOutUnidentifiedBackward
            ));
            assert_eq!(
                Some(&keys[2].1),
                profile
                    .hotkey_logged_out_unidentified_cycle_backward
                    .as_ref()
            );
            profile.hotkey_logged_out_unidentified_cycle_forward = None;
            let keys = cycle_hotkeys(&profile);
            assert_eq!(keys.len(), 2);
            assert_eq!(keys[1].0, CycleCommand::LoggedOutUnidentifiedBackward);
            profile.hotkey_logged_out_unidentified_cycle_backward = None;
            assert_eq!(cycle_hotkeys(&profile).len(), 1);
            profile.cycle_groups[0].hotkey_forward = None;
            assert!(cycle_hotkeys(&profile).is_empty());
        }
    }

    /// Run the real daemon entry point on its own thread and accept its bootstrap channels.
    fn launch_daemon() -> (std::thread::JoinHandle<Result<()>>, BootstrapMessage) {
        assert_eq!(
            std::env::var("EPM_X11_TESTS").as_deref(),
            Ok("1"),
            "run display tests with EPM_X11_TESTS=1 under an isolated Xvfb server"
        );
        let (server, name) = ipc::IpcOneShotServer::<BootstrapMessage>::new().unwrap();
        let daemon = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(run_daemon(name))
        });
        let (_, bootstrap) = server.accept().unwrap();
        (daemon, bootstrap)
    }

    #[test]
    #[ignore = "requires isolated Xvfb and EPM_X11_TESTS=1"]
    fn root_button_press_held_elsewhere_keeps_window_discovery() {
        assert_eq!(
            std::env::var("EPM_X11_TESTS").as_deref(),
            Ok("1"),
            "run display tests with EPM_X11_TESTS=1 under an isolated Xvfb server"
        );
        for contended in [false, true] {
            // Only one client may select ButtonPress on a window, as some window managers do.
            let (other, screen_num) = x11rb::connect(None).unwrap();
            let root = other.setup().roots[screen_num].root;
            if contended {
                other
                    .change_window_attributes(
                        root,
                        &ChangeWindowAttributesAux::new().event_mask(EventMask::BUTTON_PRESS),
                    )
                    .unwrap()
                    .check()
                    .unwrap();
            }

            let (conn, ..) = initialize_x11().unwrap();
            let attributes = conn.get_window_attributes(root).unwrap().reply().unwrap();
            let clicks = attributes.your_event_mask.contains(EventMask::BUTTON_PRESS);
            assert_eq!(clicks, !contended);

            // A window created after startup must still be discovered.
            let window = other.generate_id().unwrap();
            other
                .create_window(
                    x11rb::COPY_DEPTH_FROM_PARENT,
                    window,
                    root,
                    0,
                    0,
                    10,
                    10,
                    0,
                    WindowClass::INPUT_OUTPUT,
                    x11rb::COPY_FROM_PARENT,
                    &CreateWindowAux::new(),
                )
                .unwrap()
                .check()
                .unwrap();
            conn.get_input_focus().unwrap().reply().unwrap();
            let mut created = false;
            while let Some(event) = conn.poll_for_event().unwrap() {
                created |= matches!(
                    event,
                    x11rb::protocol::Event::CreateNotify(event) if event.window == window
                );
            }
            assert!(
                created,
                "contended: {contended}: no CreateNotify after startup"
            );
        }
    }

    #[test]
    #[ignore = "requires isolated Xvfb and EPM_X11_TESTS=1"]
    fn undecodable_initial_config_fails_the_daemon() {
        let (daemon, (config_tx, status_rx)) = launch_daemon();
        // Any value that is not a ConfigMessage, sent down the same channel.
        let raw: IpcSender<u32> = config_tx.to_opaque().to();
        raw.send(u32::MAX).unwrap();
        let error = daemon
            .join()
            .unwrap()
            .expect_err("an undecodable configuration must fail the daemon");
        assert!(
            format!("{error:#}").contains("Failed to receive initial configuration"),
            "{error:#}"
        );
        drop(status_rx);
    }

    #[test]
    #[ignore = "requires isolated Xvfb and EPM_X11_TESTS=1"]
    fn stop_before_initial_config_is_a_clean_exit() {
        // The Manager stops a child it could not configure, or exits while it starts.
        for send_shutdown in [true, false] {
            let (daemon, (config_tx, status_rx)) = launch_daemon();
            if send_shutdown {
                config_tx.send(ConfigMessage::Shutdown).unwrap();
            }
            drop(config_tx);
            let result = daemon.join().unwrap();
            assert!(
                result.is_ok(),
                "send_shutdown: {send_shutdown}, result: {result:?}"
            );
            drop(status_rx);
        }
    }

    #[test]
    #[ignore = "requires isolated Xvfb and EPM_X11_TESTS=1"]
    fn unidentified_commands_work_in_both_modes() {
        with_x11(|ctx| {
            for mode in [
                LoggedOutUnidentifiedCycleMode::SeparateHotkeys,
                LoggedOutUnidentifiedCycleMode::AppendToGroups,
            ] {
                with_daemon(ctx, false, |events| {
                    events
                        .daemon_config
                        .profile
                        .hotkey_logged_out_unidentified_cycle_mode = mode;
                    let alice = SourceIdentity::eve("Alice");
                    events
                        .sources
                        .register(10, TrackedSource::from(alice.clone()));
                    events.sources.register(20, TrackedSource::eve(""));
                    events.sources.register(30, TrackedSource::eve(""));
                    events
                        .sources
                        .register(40, TrackedSource::logged_out_after("Bob"));
                    let keys = HashMap::new();
                    let mut run = |command| {
                        let target = handle_cycle_command(events, &command, None, &keys);
                        if let Some((window, identity)) = &target {
                            // The main loop records the current window after activation.
                            assert!(events.cycle_state.set_current_by_window_with_identity(
                                events.sources,
                                *window,
                                identity.as_ref()
                            ));
                        }
                        target
                    };
                    assert_eq!(
                        run(CycleCommand::LoggedOutUnidentifiedForward),
                        Some((20, None))
                    );
                    assert_eq!(
                        run(CycleCommand::LoggedOutUnidentifiedForward),
                        Some((30, None))
                    );
                    assert_eq!(
                        run(CycleCommand::LoggedOutUnidentifiedForward),
                        Some((20, None))
                    );
                    assert_eq!(
                        run(CycleCommand::LoggedOutUnidentifiedBackward),
                        Some((30, None))
                    );
                    let group = events.daemon_config.profile.cycle_groups[0].name.clone();
                    for (command, unidentified_window) in [
                        (CycleCommand::Forward(group.clone()), 20),
                        (CycleCommand::Backward(group), 30),
                    ] {
                        assert!(events.cycle_state.set_current_by_window_with_identity(
                            events.sources,
                            10,
                            Some(&alice)
                        ));
                        let expected = if mode == LoggedOutUnidentifiedCycleMode::AppendToGroups {
                            Some((unidentified_window, None))
                        } else {
                            Some((10, Some(alice.clone())))
                        };
                        assert_eq!(
                            handle_cycle_command(events, &command, None, &keys),
                            expected
                        );
                    }
                });
            }
        });
    }

    #[test]
    fn cycle_group_startup_rejects_duplicates_and_preserves_distinct_orders() {
        use crate::config::profile::CycleGroup;
        let mut profile = Profile {
            cycle_groups: [("Fleet", "Alice"), ("Other", "Bob")]
                .into_iter()
                .map(|(name, character)| CycleGroup {
                    name: name.into(),
                    cycle_list: vec![CycleSlot::Eve(character.into())],
                    hotkey_forward: None,
                    hotkey_backward: None,
                })
                .collect(),
            ..Profile::default()
        };
        let mut cycle = initialize_cycle_state(&profile).unwrap();
        let mut sources = SourceRegistry::default();
        sources.register(1, TrackedSource::eve("Alice"));
        sources.register(2, TrackedSource::eve("Bob"));
        assert_eq!(
            cycle.cycle_forward(&sources, "Fleet", LoggedOutCycling::LiveOnly, false),
            Some((1, Some(SourceIdentity::eve("Alice"))))
        );
        assert_eq!(
            cycle.cycle_forward(&sources, "Other", LoggedOutCycling::LiveOnly, false),
            Some((2, Some(SourceIdentity::eve("Bob"))))
        );
        for invalid in ["Fleet", "fleet", "", " Fleet "] {
            profile.cycle_groups[1].name = invalid.into();
            assert!(initialize_cycle_state(&profile).is_err());
        }
    }

    fn with_x11(test: impl FnOnce(&AppContext<'_>)) {
        assert_eq!(
            std::env::var("EPM_X11_TESTS").as_deref(),
            Ok("1"),
            "run display tests with EPM_X11_TESTS=1 under an isolated Xvfb server"
        );
        let (conn, screen_number) = x11rb::connect(None).unwrap();
        let screen = &conn.setup().roots[screen_number];
        let atoms = CachedAtoms::new(&conn).unwrap();
        let formats = CachedFormats::new(&conn, screen).unwrap();
        let compositor = crate::x11::CompositorState::new(&conn, screen_number).unwrap();
        // Fixture windows belong to this connection and disappear when it closes.
        test(&AppContext {
            conn: &conn,
            screen,
            atoms: &atoms,
            formats: &formats,
            compositor: &compositor,
        });
    }

    fn with_daemon<'a>(
        ctx: &AppContext<'a>,
        thumbnail_enabled: bool,
        test: impl FnOnce(&mut EventContext<'a, '_>),
    ) {
        let mut profile = Profile {
            thumbnail_enabled,
            ..Profile::default()
        };
        profile.cycle_groups[0].cycle_list = vec![
            CycleSlot::Eve("Alice".into()),
            CycleSlot::Source("Alice".into()),
        ];
        let mut config = DaemonConfig {
            profile,
            profile_hotkeys: HashMap::new(),
            runtime_hidden: false,
        };
        let font = FontRenderer::resolve_from_config(ctx.conn, "sans-serif", 12.0).unwrap();
        let (tx, _rx) = ipc::channel().unwrap();
        test(&mut EventContext {
            app_ctx: ctx,
            eve_clients: &mut HashMap::new(),
            session_state: &mut SessionState::new(),
            cycle_state: &mut CycleState::new(config.profile.cycle_groups.clone()),
            sources: &mut SourceRegistry::default(),
            group_drag_state: &mut GroupDragState::default(),
            status_tx: &tx,
            font_renderer: &font,
            display_config: &config.build_display_config(),
            daemon_config: &mut config,
        });
    }

    fn window(ctx: &AppContext<'_>, parent: Window) -> Window {
        let id = ctx.conn.generate_id().unwrap();
        ctx.conn
            .create_window(
                ctx.screen.root_depth,
                id,
                parent,
                0,
                0,
                400,
                300,
                0,
                WindowClass::INPUT_OUTPUT,
                ctx.screen.root_visual,
                &CreateWindowAux::new(),
            )
            .unwrap()
            .check()
            .unwrap();
        ctx.conn.map_window(id).unwrap().check().unwrap();
        id
    }

    fn focus(ctx: &AppContext<'_>, window: Option<Window>) {
        ctx.conn
            .change_property32(
                PropMode::REPLACE,
                ctx.screen.root,
                ctx.atoms.net_active_window,
                AtomEnum::WINDOW,
                &window.into_iter().collect::<Vec<_>>(),
            )
            .unwrap()
            .check()
            .unwrap();
    }

    fn preview_pixels(ctx: &AppContext<'_>, thumbnail: &Thumbnail<'_>) -> Vec<u32> {
        let reply = ctx
            .conn
            .get_image(
                ImageFormat::Z_PIXMAP,
                thumbnail.window(),
                0,
                0,
                thumbnail.dimensions.width,
                thumbnail.dimensions.height,
                u32::MAX,
            )
            .unwrap()
            .reply()
            .unwrap();
        assert_eq!(
            reply.data.len(),
            usize::from(thumbnail.dimensions.width) * usize::from(thumbnail.dimensions.height) * 4
        );
        reply
            .data
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&bytes| {
                let pixel = if ctx.conn.setup().image_byte_order == ImageOrder::LSB_FIRST {
                    u32::from_le_bytes(bytes)
                } else {
                    u32::from_be_bytes(bytes)
                };
                pixel & 0xFFFFFF
            })
            .collect()
    }

    #[test]
    #[ignore = "requires isolated Xvfb and EPM_X11_TESTS=1"]
    fn startup_preserves_detected_minimized_preview() {
        with_x11(|ctx| {
            use x11rb::protocol::damage::ConnectionExt as _;
            ctx.conn
                .damage_query_version(1, 1)
                .unwrap()
                .reply()
                .unwrap();
            with_daemon(ctx, true, |events| {
                let src = window(ctx, ctx.screen.root);
                let identity =
                    super::super::window_detection::WindowIdentity::new_eve("Alice".into());
                events.sources.register(src, identity.tracked_source());
                ctx.conn
                    .change_property32(
                        PropMode::REPLACE,
                        src,
                        ctx.atoms.net_wm_state,
                        AtomEnum::ATOM,
                        &[ctx.atoms.net_wm_state_hidden],
                    )
                    .unwrap()
                    .check()
                    .unwrap();
                let thumbnail =
                    super::super::window_detection::check_and_create_window(events, src, &identity)
                        .unwrap()
                        .unwrap();
                assert!(thumbnail.state.is_minimized());
                let before = preview_pixels(ctx, &thumbnail);
                assert!(before.contains(&0));
                assert!(
                    before.iter().any(|&pixel| pixel != 0),
                    "minimized overlay must be visible"
                );
                events.eve_clients.insert(src, thumbnail);
                initialize_thumbnail_borders(events);
                let thumbnail = &events.eve_clients[&src];
                assert!(thumbnail.state.is_minimized());
                assert!(preview_pixels(ctx, thumbnail) == before);
            });
        });
    }

    fn toggle(events: &mut EventContext<'_, '_>) {
        let focused = focused_source(events.app_ctx, events.eve_clients, events.sources);
        assert_eq!(
            handle_cycle_command(events, &CycleCommand::ToggleSkip, focused, &HashMap::new()),
            None
        );
    }

    #[test]
    #[ignore = "requires isolated Xvfb and EPM_X11_TESTS=1"]
    fn toggle_skip_without_thumbnails() {
        with_x11(|ctx| {
            with_daemon(ctx, false, |events| {
                let alice = SourceIdentity::eve("Alice");
                let custom_alice = SourceIdentity::custom("Alice");
                let eve = window(ctx, ctx.screen.root);
                let custom = window(ctx, ctx.screen.root);
                let child = window(ctx, eve);
                events
                    .sources
                    .register(eve, TrackedSource::from(alice.clone()));
                events
                    .sources
                    .register(custom, TrackedSource::from(custom_alice.clone()));
                assert!(!events.daemon_config.profile.thumbnail_enabled);
                assert!(events.eve_clients.is_empty());
                focus(ctx, Some(eve));
                toggle(events);
                assert!(events.cycle_state.is_skipped(Some(&alice)));
                assert!(!events.cycle_state.is_skipped(Some(&custom_alice)));
                let group = events.daemon_config.profile.cycle_groups[0].name.clone();
                for _ in 0..3 {
                    assert_eq!(
                        events.cycle_state.cycle_forward(
                            events.sources,
                            &group,
                            LoggedOutCycling::LiveOnly,
                            false
                        ),
                        Some((custom, Some(custom_alice.clone())))
                    );
                }
                focus(ctx, Some(child));
                toggle(events);
                assert!(!events.cycle_state.is_skipped(Some(&alice)));
                focus(ctx, Some(custom));
                toggle(events);
                assert!(events.cycle_state.is_skipped(Some(&custom_alice)));
                assert_eq!(
                    events.cycle_state.cycle_forward(
                        events.sources,
                        &group,
                        LoggedOutCycling::LiveOnly,
                        false
                    ),
                    Some((eve, Some(alice.clone())))
                );
                toggle(events);
                assert!(!events.cycle_state.is_skipped(Some(&custom_alice)));

                // Remembered identity works independently of the logged-out cycling option.
                events.daemon_config.profile.hotkey_logged_out_cycle = false;
                // Logging out keeps Alice as the window's history.
                events.sources.register(eve, TrackedSource::eve(""));
                focus(ctx, Some(eve));
                toggle(events);
                assert!(events.cycle_state.is_skipped(Some(&alice)));
                toggle(events);
                let bob = SourceIdentity::eve("Bob");
                events
                    .sources
                    .register(eve, TrackedSource::from(bob.clone()));
                toggle(events);
                assert!(events.cycle_state.is_skipped(Some(&bob)));
                assert!(!events.cycle_state.is_skipped(Some(&alice)));
                toggle(events);

                let unknown = window(ctx, ctx.screen.root);
                events.sources.register(unknown, TrackedSource::eve(""));
                // Untracked windows have no history to identify them.
                let untracked = window(ctx, ctx.screen.root);
                for active in [Some(unknown), Some(untracked), None, Some(0)] {
                    focus(ctx, active);
                    toggle(events);
                    assert!(!events.cycle_state.is_skipped(Some(&alice)));
                    assert!(!events.cycle_state.is_skipped(Some(&bob)));
                    assert!(!events.cycle_state.is_skipped(Some(&custom_alice)));
                }
                // A never-identified client has no identity to skip.
                focus(ctx, Some(unknown));
                toggle(events);
                assert!(
                    !events
                        .cycle_state
                        .is_skipped(Some(&SourceIdentity::eve(String::new())))
                );
            })
        });
    }

    /// Runs `test` with clients of Alice, Bob and Charlie that have no previews.
    fn with_pilots<'a>(
        ctx: &AppContext<'a>,
        test: impl FnOnce(&mut EventContext<'a, '_>, [Window; 3]),
    ) {
        with_daemon(ctx, false, |events| {
            let clients = PILOTS.map(|name| {
                let client = window(ctx, ctx.screen.root);
                events.sources.register(client, TrackedSource::eve(name));
                client
            });
            test(events, clients);
        });
    }

    const PILOTS: [&str; 3] = ["Alice", "Bob", "Charlie"];

    fn set_input_focus(ctx: &AppContext<'_>, window: Window) {
        ctx.conn
            .set_input_focus(InputFocus::PARENT, window, 0u32)
            .unwrap()
            .check()
            .unwrap();
    }

    /// Presses the skip shortcut twice and returns the pilot it acted on.
    fn skipped_pilot(events: &mut EventContext<'_, '_>) -> Option<&'static str> {
        toggle(events);
        let mut skipped = PILOTS.into_iter().filter(|name| {
            events
                .cycle_state
                .is_skipped(Some(&SourceIdentity::eve(*name)))
        });
        let pilot = skipped.next();
        assert_eq!(skipped.next(), None);
        toggle(events);
        pilot
    }

    #[test]
    #[ignore = "requires isolated Xvfb and EPM_X11_TESTS=1"]
    fn toggle_skip_acts_on_the_client_with_the_keyboard_focus() {
        with_x11(|ctx| {
            with_pilots(ctx, |events, [alice, bob, _]| {
                let outside = window(ctx, ctx.screen.root);
                let nested = window(ctx, window(ctx, window(ctx, bob)));
                let root = ctx.screen.root;
                for (focused, active, expected) in [
                    // `_NET_ACTIVE_WINDOW` lags behind the focus, or names another program.
                    (bob, Some(alice), Some("Bob")),
                    (bob, Some(outside), Some("Bob")),
                    (bob, None, Some("Bob")),
                    (nested, Some(alice), Some("Bob")),
                    (outside, Some(alice), None),
                    // Without a focused window it is all there is to go by.
                    (root, Some(alice), Some("Alice")),
                    (x11rb::NONE, Some(alice), Some("Alice")),
                    (
                        u32::from(InputFocus::POINTER_ROOT),
                        Some(alice),
                        Some("Alice"),
                    ),
                    (root, Some(outside), None),
                ] {
                    set_input_focus(ctx, focused);
                    focus(ctx, active);
                    assert_eq!(
                        skipped_pilot(events),
                        expected,
                        "focus {focused:#x}, active window {active:?}, Bob is {bob:#x}"
                    );
                }

                // In PointerRoot mode the window under the pointer gets the keys.
                set_input_focus(ctx, u32::from(InputFocus::POINTER_ROOT));
                focus(ctx, Some(alice));
                for (under_pointer, expected) in [(bob, Some("Bob")), (outside, None)] {
                    let above = ConfigureWindowAux::new().stack_mode(StackMode::ABOVE);
                    ctx.conn.configure_window(under_pointer, &above).unwrap();
                    ctx.conn
                        .warp_pointer(x11rb::NONE, under_pointer, 0, 0, 0, 0, 10, 10)
                        .unwrap()
                        .check()
                        .unwrap();
                    assert_eq!(skipped_pilot(events), expected);
                }
            });
        });
    }

    #[test]
    #[ignore = "requires isolated Xvfb and EPM_X11_TESTS=1"]
    fn toggle_skip_right_after_a_switch_acts_on_the_requested_client() {
        with_x11(|ctx| {
            with_pilots(ctx, |events, [alice, bob, charlie]| {
                set_input_focus(ctx, alice);
                activation::begin(
                    events,
                    bob,
                    Some(&SourceIdentity::eve("Bob")),
                    0,
                    ActivationOrigin::Hotkey,
                );
                // Bob's client is slow to take the focus. The window manager may be ahead of it.
                for active in [alice, bob] {
                    focus(ctx, Some(active));
                    assert_eq!(skipped_pilot(events), Some("Bob"));
                }
                // The user went somewhere else in the meantime.
                let outside = window(ctx, ctx.screen.root);
                set_input_focus(ctx, outside);
                focus(ctx, Some(outside));
                assert_eq!(skipped_pilot(events), None);
                set_input_focus(ctx, charlie);
                assert_eq!(skipped_pilot(events), Some("Charlie"));
            });
        });
    }

    #[test]
    #[ignore = "requires isolated Xvfb and EPM_X11_TESTS=1"]
    fn toggle_skip_preserves_thumbnail_visibility_and_focus_matching() {
        with_x11(|ctx| {
            with_daemon(ctx, true, |events| {
                let (display, font) = (events.display_config, events.font_renderer);
                for identity in [
                    SourceIdentity::eve("Alice"),
                    SourceIdentity::custom("Alice"),
                ] {
                    let frame = window(ctx, ctx.screen.root);
                    let src = window(ctx, frame);
                    events
                        .sources
                        .register(src, TrackedSource::from(identity.clone()));
                    let thumbnail = Thumbnail::new(
                        ctx,
                        identity.kind,
                        identity.name.clone(),
                        None,
                        src,
                        display,
                        font,
                        None,
                        Dimensions::new(160, 100),
                        PreviewMode::default(),
                        false,
                    )
                    .unwrap();
                    let preview = thumbnail.window();
                    assert_eq!(thumbnail.parent(), Some(frame));
                    events.eve_clients.insert(src, thumbnail);
                    for blocked in [false, true] {
                        events.daemon_config.runtime_hidden = blocked;
                        events
                            .eve_clients
                            .get_mut(&src)
                            .unwrap()
                            .set_visibility_blocked(blocked, display, font)
                            .unwrap();
                        for active in [src, preview, frame] {
                            focus(ctx, Some(active));
                            for expected_skip in [true, false] {
                                toggle(events);
                                assert_eq!(
                                    events.cycle_state.is_skipped(Some(&identity)),
                                    expected_skip
                                );
                                assert_eq!(events.eve_clients[&src].is_visible(), !blocked);
                                assert_eq!(
                                    ctx.conn
                                        .get_window_attributes(preview)
                                        .unwrap()
                                        .reply()
                                        .unwrap()
                                        .map_state,
                                    if blocked {
                                        MapState::UNMAPPED
                                    } else {
                                        MapState::VIEWABLE
                                    }
                                );
                                assert_eq!(
                                    crate::x11::get_active_window(ctx.conn, ctx.screen, ctx.atoms)
                                        .unwrap(),
                                    Some(active)
                                );
                                assert_eq!(events.daemon_config.runtime_hidden, blocked);
                            }
                        }
                    }
                    events.eve_clients.remove(&src);
                }
            })
        });
    }

    #[test]
    #[ignore = "requires isolated Xvfb and EPM_X11_TESTS=1"]
    fn toggle_skip_survives_border_failure() {
        with_x11(|ctx| {
            with_x11(|render_ctx| {
                with_daemon(ctx, false, |events| {
                    let (display, font) = (events.display_config, events.font_renderer);
                    let identity = SourceIdentity::eve("Alice");
                    let src = window(ctx, ctx.screen.root);
                    events
                        .sources
                        .register(src, TrackedSource::from(identity.clone()));
                    let thumbnail = Thumbnail::new(
                        render_ctx,
                        identity.kind,
                        identity.name.clone(),
                        None,
                        src,
                        display,
                        font,
                        None,
                        Dimensions::new(160, 100),
                        PreviewMode::default(),
                        false,
                    )
                    .unwrap();
                    // Disconnect only the fixture's rendering client; focus lookup uses the live connection.
                    ctx.conn
                        .kill_client(thumbnail.window())
                        .unwrap()
                        .check()
                        .unwrap();
                    assert!(render_ctx.conn.get_input_focus().unwrap().reply().is_err());
                    // X11 void requests can buffer after disconnect. Exhaust that buffer
                    // with bounded writes so the handler sees a synchronous render error.
                    assert!((0..8192).any(|_| render_ctx.conn.no_operation().is_err()));
                    assert!(thumbnail.border(display, false, true, font).is_err());
                    events.eve_clients.insert(src, thumbnail);
                    focus(ctx, Some(src));
                    toggle(events);
                    assert!(events.cycle_state.is_skipped(Some(&identity)));
                    toggle(events);
                    assert!(!events.cycle_state.is_skipped(Some(&identity)));
                })
            })
        });
    }
    // Observe the actual daemon with a real passive grab and a controlled WM.
    // The fixture delivers the command after KeyPress; it does not run the listener.
    // release_at_transfer: -1 just before focus, 1 just after, 0 uses release_delay_ms.
    fn confirmed_activation_case(
        minimize: bool,
        restore_delay_ms: u64,
        release_delay_ms: u64,
        pointer_inside: bool,
        release_at_transfer: i8,
        pointer_root: bool,
        flood_events: bool,
    ) {
        use std::time::{Duration, Instant};
        use x11rb::protocol::{Event, xtest::ConnectionExt as _};
        with_x11(|ctx| {
            let mut profile = Profile {
                thumbnail_enabled: true,
                thumbnail_hide_not_focused: true,
                client_minimize_on_switch: minimize,
                hotkey_require_eve_focus: true,
                ..Profile::default()
            };
            profile.cycle_groups[0].cycle_list =
                vec![CycleSlot::Eve("Alice".into()), CycleSlot::Eve("Bob".into())];
            let group = profile.cycle_groups[0].name.clone();
            let mut config = DaemonConfig {
                profile,
                profile_hotkeys: HashMap::new(),
                runtime_hidden: false,
            };
            let display = config.build_display_config();
            let font = FontRenderer::resolve_from_config(ctx.conn, "sans-serif", 12.0).unwrap();
            let a = window(ctx, ctx.screen.root);
            let b = window(ctx, ctx.screen.root);
            let mut cycle = CycleState::new(config.profile.cycle_groups.clone());
            let mut sources = SourceRegistry::default();
            let mut thumbnails = HashMap::new();
            for (src, name) in [(a, "Alice"), (b, "Bob")] {
                sources.register(src, TrackedSource::eve(name));
                ctx.conn
                    .change_window_attributes(
                        src,
                        &ChangeWindowAttributesAux::new().event_mask(
                            EventMask::FOCUS_CHANGE
                                | EventMask::STRUCTURE_NOTIFY
                                | EventMask::PROPERTY_CHANGE,
                        ),
                    )
                    .unwrap()
                    .check()
                    .unwrap();
                let thumbnail = Thumbnail::new(
                    ctx,
                    crate::common::types::SourceKind::Eve,
                    name.into(),
                    None,
                    src,
                    &display,
                    &font,
                    None,
                    Dimensions::new(160, 100),
                    PreviewMode::default(),
                    false,
                )
                .unwrap();
                thumbnails.insert(src, thumbnail);
            }
            let preview_b = thumbnails[&b].window();
            cycle.set_current_by_window_with_identity(
                &sources,
                a,
                Some(&SourceIdentity::eve("Alice")),
            );
            super::super::border_update::sync_focused_borders(
                &mut thumbnails,
                &cycle,
                &display,
                &font,
                a,
                super::super::border_update::BorderFocus::Observed,
                "audit initial focus",
            );
            ctx.conn
                .configure_window(a, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE))
                .unwrap()
                .check()
                .unwrap();
            ctx.conn
                .warp_pointer(
                    x11rb::NONE,
                    ctx.screen.root,
                    0,
                    0,
                    0,
                    0,
                    if pointer_inside { 300 } else { 900 },
                    if pointer_inside { 200 } else { 700 },
                )
                .unwrap()
                .check()
                .unwrap();
            ctx.conn
                .set_input_focus(
                    if pointer_root {
                        InputFocus::POINTER_ROOT
                    } else {
                        InputFocus::PARENT
                    },
                    a,
                    0u32,
                )
                .unwrap()
                .check()
                .unwrap();
            ctx.conn
                .change_property32(
                    PropMode::REPLACE,
                    ctx.screen.root,
                    ctx.atoms.net_active_window,
                    AtomEnum::WINDOW,
                    &[a],
                )
                .unwrap()
                .check()
                .unwrap();
            if minimize {
                ctx.conn.unmap_window(b).unwrap().check().unwrap();
            }
            let (wm, _) = x11rb::connect(None).unwrap();
            let root = ctx.screen.root;
            let active_atom = ctx.atoms.net_active_window;
            let change_atom = ctx.atoms.wm_change_state;
            wm.change_window_attributes(
                root,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::SUBSTRUCTURE_REDIRECT),
            )
            .unwrap()
            .check()
            .unwrap();
            let (hotkey_tx, hotkey_rx) = mpsc::channel(32);
            let (config_tx, config_rx) = ipc::channel().unwrap();
            let (status_tx, _status_rx) = ipc::channel().unwrap();
            let wm_task = std::thread::spawn(move || {
                for src in [a, b] {
                    wm.change_window_attributes(
                        src,
                        &ChangeWindowAttributesAux::new().event_mask(EventMask::FOCUS_CHANGE),
                    )
                    .unwrap()
                    .check()
                    .unwrap();
                }
                wm.grab_key(
                    false,
                    root,
                    ModMask::from(0u16),
                    112,
                    GrabMode::ASYNC,
                    GrabMode::SYNC,
                )
                .unwrap()
                .check()
                .unwrap();
                wm.xtest_fake_input(KEY_PRESS_EVENT, 112, 0, root, 0, 0, 0)
                    .unwrap()
                    .check()
                    .unwrap();
                let start = Instant::now();
                let mut activation_time = None;
                let mut restored_time = None;
                let mut minimized_early = false;
                let mut saw_minimize = false;
                let mut saw_restore_request = false;
                let mut released_time = None;
                let mut command_sent = false;
                while start.elapsed() < Duration::from_secs(3) {
                    while let Some(event) = wm.poll_for_event().unwrap() {
                        match event {
                            Event::KeyPress(e) if !command_sent => {
                                command_sent = true;
                                wm.allow_events(Allow::ASYNC_KEYBOARD, e.time)
                                    .unwrap()
                                    .check()
                                    .unwrap();
                                hotkey_tx
                                    .blocking_send(TimestampedCommand {
                                        command: CycleCommand::Forward(group.clone()),
                                        timestamp: e.time,
                                    })
                                    .unwrap();
                            }
                            Event::FocusIn(e) => {
                                eprintln!(
                                    "focus IN source={} mode={:?} detail={:?}",
                                    if e.event == a { "A" } else { "B" },
                                    e.mode,
                                    e.detail
                                );
                            }
                            Event::FocusOut(e) => {
                                eprintln!(
                                    "focus OUT source={} mode={:?} detail={:?}",
                                    if e.event == a { "A" } else { "B" },
                                    e.mode,
                                    e.detail
                                );
                            }
                            Event::MapRequest(e) if e.window == b => {
                                saw_restore_request = true;
                            }
                            Event::ConfigureRequest(e) => {
                                // Accept stacking requests without restoring a hidden client.
                                wm.configure_window(
                                    e.window,
                                    &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
                                )
                                .unwrap()
                                .check()
                                .unwrap();
                            }
                            Event::ClientMessage(e) if e.type_ == active_atom && e.window == b => {
                                if activation_time.is_none() {
                                    activation_time = Some(Instant::now());
                                }
                            }
                            Event::ClientMessage(e)
                                if e.type_ == change_atom
                                    && e.window == a
                                    && e.data.as_data32()[0] == 3 =>
                            {
                                saw_minimize = true;
                                let focus = wm.get_input_focus().unwrap().reply().unwrap().focus;
                                let target_map = wm
                                    .get_window_attributes(b)
                                    .unwrap()
                                    .reply()
                                    .unwrap()
                                    .map_state;
                                minimized_early |= focus != b || target_map != MapState::VIEWABLE;
                                eprintln!(
                                    "minimize={minimize}, restore_delay={restore_delay_ms}ms: old-client minimize at {:?}; target map={target_map:?}, focus_is_target={}",
                                    activation_time.map(|t: Instant| t.elapsed()),
                                    focus == b
                                );
                                wm.unmap_window(a).unwrap().check().unwrap();
                            }
                            _ => {}
                        }
                    }
                    if restored_time.is_none()
                        && activation_time
                            .is_some_and(|t| t.elapsed() >= Duration::from_millis(restore_delay_ms))
                    {
                        wm.map_window(b).unwrap().check().unwrap();
                        if release_at_transfer == -1 {
                            wm.xtest_fake_input(KEY_RELEASE_EVENT, 112, 0, root, 0, 0, 0)
                                .unwrap()
                                .check()
                                .unwrap();
                            released_time = Some(Instant::now());
                            eprintln!("key release immediately BEFORE focus transfer");
                        }
                        wm.set_input_focus(
                            if pointer_root {
                                InputFocus::POINTER_ROOT
                            } else {
                                InputFocus::PARENT
                            },
                            b,
                            0u32,
                        )
                        .unwrap()
                        .check()
                        .unwrap();
                        if release_at_transfer == 1 {
                            wm.xtest_fake_input(KEY_RELEASE_EVENT, 112, 0, root, 0, 0, 0)
                                .unwrap()
                                .check()
                                .unwrap();
                            released_time = Some(Instant::now());
                            eprintln!("key release immediately AFTER focus transfer");
                        }
                        wm.change_property32(
                            PropMode::REPLACE,
                            root,
                            active_atom,
                            AtomEnum::WINDOW,
                            &[b],
                        )
                        .unwrap()
                        .check()
                        .unwrap();
                        restored_time = Some(Instant::now());
                    }
                    if release_at_transfer == 0
                        && released_time.is_none()
                        && activation_time
                            .is_some_and(|t| t.elapsed() >= Duration::from_millis(release_delay_ms))
                    {
                        eprintln!(
                            "key release: target_focus={} pointer_target={}",
                            wm.get_input_focus().unwrap().reply().unwrap().focus == b,
                            wm.query_pointer(root).unwrap().reply().unwrap().child == b
                        );
                        wm.xtest_fake_input(KEY_RELEASE_EVENT, 112, 0, root, 0, 0, 0)
                            .unwrap()
                            .check()
                            .unwrap();
                        released_time = Some(Instant::now());
                    }
                    if restored_time.is_some_and(|t| t.elapsed() >= Duration::from_millis(200))
                        && released_time.is_some_and(|t| t.elapsed() >= Duration::from_millis(200))
                    {
                        break;
                    }
                    if flood_events {
                        // More events than one daemon batch, throughout the pending interval.
                        for value in 0..512u32 {
                            wm.change_property32(
                                PropMode::REPLACE,
                                a,
                                AtomEnum::WM_COMMAND,
                                AtomEnum::CARDINAL,
                                &[value],
                            )
                            .unwrap();
                        }
                        wm.flush().unwrap();
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                let final_focus = wm.get_input_focus().unwrap().reply().unwrap().focus;
                let visible = wm
                    .get_window_attributes(preview_b)
                    .unwrap()
                    .reply()
                    .unwrap()
                    .map_state
                    == MapState::VIEWABLE;
                eprintln!(
                    "RESULT transfer_release={release_at_transfer} minimize={minimize} restore_ms={restore_delay_ms} release_ms={release_delay_ms} pointer_inside={pointer_inside} early_minimize={minimized_early} restore_request={saw_restore_request} focused={} visible={visible}",
                    final_focus == b
                );
                assert!(released_time.is_some());
                config_tx.send(ConfigMessage::Shutdown).unwrap();
                (
                    minimized_early,
                    saw_minimize,
                    restored_time.is_some(),
                    final_focus == b,
                    visible,
                )
            });
            let mut events = EventContext {
                app_ctx: ctx,
                daemon_config: &mut config,
                eve_clients: &mut thumbnails,
                session_state: &mut SessionState::new(),
                cycle_state: &mut cycle,
                sources: &mut sources,
                group_drag_state: &mut GroupDragState::default(),
                status_tx: &status_tx,
                font_renderer: &font,
                display_config: &display,
            };
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let signal =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::user_defined1())
                        .unwrap();
                tokio::time::timeout(
                    Duration::from_secs(5),
                    run_event_loop(
                        &mut events,
                        HotkeyResources {
                            handle: None,
                            rx: hotkey_rx,
                            groups: HotkeyGroups::new(),
                        },
                        signal,
                        config_rx,
                        AllowedWindows::default(),
                    ),
                )
                .await
                .unwrap()
                .unwrap();
            });
            let (early, saw_minimize, restored, focused, visible) = wm_task.join().unwrap();
            assert!(restored && focused, "fixture must restore and focus target");
            assert!(!early, "must not minimize before target focus and mapping");
            assert!(visible, "successful switch must retain previews");
            assert_eq!(saw_minimize, minimize && restore_delay_ms < 1000);
        });
    }

    #[test]
    #[ignore = "requires isolated Xvfb and EPM_X11_TESTS=1"]
    fn confirmed_activation_grab_restore_matrix() {
        for pointer_root in [false, true] {
            for minimize in [false, true] {
                for inside in [false, true] {
                    for delay in [0, 150] {
                        for release_at_transfer in [-1, 1] {
                            confirmed_activation_case(
                                minimize,
                                delay,
                                0,
                                inside,
                                release_at_transfer,
                                pointer_root,
                                false,
                            );
                        }
                    }
                }
            }
        }
        // A released grab while the WM is still restoring the target.
        confirmed_activation_case(true, 150, 50, false, 0, false, false);
        confirmed_activation_case(true, 150, 50, false, 0, true, false);
    }
    #[test]
    #[ignore = "requires isolated Xvfb and EPM_X11_TESTS=1"]
    fn activation_timeout_is_serviced_under_continuous_x_events() {
        confirmed_activation_case(true, 1200, 50, false, 0, false, true);
    }

    #[test]
    #[ignore = "requires isolated Xvfb and EPM_X11_TESTS=1"]
    fn heartbeat_and_shutdown_are_not_starved_by_sustained_hotkeys() {
        use std::time::Duration;
        with_x11(|ctx| {
            let mut config = DaemonConfig {
                profile: Profile {
                    thumbnail_enabled: false,
                    hotkey_require_eve_focus: true,
                    ..Profile::default()
                },
                profile_hotkeys: HashMap::new(),
                runtime_hidden: false,
            };
            let display = config.build_display_config();
            let font = FontRenderer::resolve_from_config(ctx.conn, "sans-serif", 12.0).unwrap();
            let mut sources = SourceRegistry::default();
            let source = window(ctx, ctx.screen.root);
            sources.register(source, TrackedSource::eve("Alice"));
            // The real WM focus gate accepts every command, so each one is fully processed.
            focus(ctx, Some(source));
            ctx.conn
                .set_input_focus(InputFocus::PARENT, source, 0u32)
                .unwrap()
                .check()
                .unwrap();
            let command = || TimestampedCommand {
                command: CycleCommand::Forward("missing".into()),
                timestamp: 0,
            };
            let (hotkey_tx, hotkey_rx) = mpsc::channel(128);
            for _ in 0..128 {
                hotkey_tx.try_send(command()).unwrap();
            }
            // Input stays continuously ready until the loop exits and drops the receiver.
            let producer =
                std::thread::spawn(move || while hotkey_tx.blocking_send(command()).is_ok() {});
            let (config_tx, config_rx) = ipc::channel().unwrap();
            let (status_tx, status_rx) = ipc::channel().unwrap();
            // Two heartbeats span a full interval under sustained input; only then shut down.
            let control = std::thread::spawn(move || {
                let mut heartbeats = 0;
                while heartbeats < 2 {
                    match status_rx.try_recv_timeout(Duration::from_secs(5)) {
                        Ok(DaemonMessage::Heartbeat) => heartbeats += 1,
                        Ok(_) => {}
                        Err(_) => break,
                    }
                }
                config_tx.send(ConfigMessage::Shutdown).unwrap();
                heartbeats
            });
            let mut cycle = CycleState::new(config.profile.cycle_groups.clone());
            let mut events = EventContext {
                app_ctx: ctx,
                daemon_config: &mut config,
                eve_clients: &mut HashMap::new(),
                session_state: &mut SessionState::new(),
                cycle_state: &mut cycle,
                sources: &mut sources,
                group_drag_state: &mut GroupDragState::default(),
                status_tx: &status_tx,
                font_renderer: &font,
                display_config: &display,
            };
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let result = runtime.block_on(async {
                let signal =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::user_defined1())
                        .unwrap();
                tokio::time::timeout(
                    Duration::from_secs(10),
                    run_event_loop(
                        &mut events,
                        HotkeyResources {
                            handle: None,
                            rx: hotkey_rx,
                            groups: HotkeyGroups::new(),
                        },
                        signal,
                        config_rx,
                        AllowedWindows::default(),
                    ),
                )
                .await
            });
            producer.join().unwrap();
            let heartbeats = control.join().unwrap();
            assert_eq!(
                heartbeats, 2,
                "heartbeats must continue under sustained input"
            );
            assert!(
                result.is_ok(),
                "a queued shutdown must beat sustained hotkey input"
            );
            result.unwrap().unwrap();
        });
    }

    #[test]
    #[ignore = "requires isolated Xvfb and EPM_X11_TESTS=1"]
    fn preview_toggle_preserves_cancelled_drag_release() {
        with_x11(|ctx| {
            with_daemon(ctx, false, |events| {
                *events.group_drag_state = GroupDragState::SuppressingRelease(
                    crate::daemon::group_drag::ChordButtons::Right,
                );
                handle_cycle_command(events, &CycleCommand::TogglePreviews, None, &HashMap::new());
                assert!(
                    events
                        .group_drag_state
                        .consume_suppressed_release(crate::common::constants::mouse::BUTTON_RIGHT)
                );
            })
        });
    }
}
