//! Run display tests serially on isolated Xvfb with EPM_X11_TESTS=1 and an outer timeout.
use super::*;
use crate::common::ipc::BootstrapMessage;
use crate::common::types::{Dimensions, PreviewMode};
use crate::config::profile::{CycleSlot, LoggedOutUnidentifiedCycleMode, Profile};
use crate::daemon::font::FontRenderer;
use crate::daemon::source_registry::TrackedSource;
use crate::x11::CachedFormats;
use ipc_channel::ipc;
use x11rb::wrapper::ConnectionExt as _;

fn cycle_command(group: &str, direction: CycleDirection) -> HotkeyCommand {
    HotkeyCommand::CycleGroup {
        name: group.into(),
        direction,
    }
}

/// What setting up evdev shortcuts on `device` tells the Manager. The result does not depend
/// on whether this machine lets the test read its input devices.
fn evdev_setup_error(device: Option<&str>) -> Option<String> {
    let profile = Profile {
        hotkey_backend: crate::config::HotkeyBackendType::Evdev,
        hotkey_input_device: device.map(String::from),
        hotkey_toggle_skip: Some(HotkeyBinding::new(59, false, false, false, false)),
        ..Profile::default()
    };
    let config = DaemonConfig {
        profile,
        profile_hotkeys: HashMap::new(),
        runtime_hidden: false,
    };
    let (status_tx, status_rx) = ipc::channel().unwrap();
    let mut hotkeys = listen_for_shortcuts(&config, Default::default(), &status_tx);
    // No listener thread holds the other end.
    assert_eq!(
        hotkeys.try_recv().unwrap_err(),
        mpsc::error::TryRecvError::Disconnected
    );
    match status_rx.try_recv() {
        Ok(DaemonMessage::Error(message)) => Some(message),
        _ => None,
    }
}

#[test]
fn an_input_device_that_is_gone_is_reported_to_the_manager() {
    let message =
        evdev_setup_error(Some("no-such-device-event-kbd")).expect("the Manager should be told");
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
fn every_configured_shortcut_is_listed_in_order() {
    let key = |code| Some(HotkeyBinding::new(code, false, false, false, false));
    let mut config = DaemonConfig {
        profile: Profile::default(),
        profile_hotkeys: HashMap::new(),
        runtime_hidden: false,
    };
    assert_eq!(shortcuts(&config), []);

    config.profile_hotkeys = HashMap::from([(key(7).unwrap(), "Mining".to_string())]);
    let profile = &mut config.profile;
    profile.cycle_groups[0].hotkey_forward = key(1);
    profile.cycle_groups[0].hotkey_backward = key(2);
    profile.hotkey_logged_out_unidentified_cycle_forward = key(3);
    profile.hotkey_logged_out_unidentified_cycle_backward = key(4);
    profile.hotkey_toggle_skip = key(5);
    profile.hotkey_toggle_previews = key(6);
    let group = profile.cycle_groups[0].name.clone();
    let mut expected = vec![
        (1, cycle_command(&group, CycleDirection::Forward)),
        (2, cycle_command(&group, CycleDirection::Backward)),
        (3, HotkeyCommand::CycleUnidentified(CycleDirection::Forward)),
        (
            4,
            HotkeyCommand::CycleUnidentified(CycleDirection::Backward),
        ),
        (5, HotkeyCommand::ToggleSkip),
        (6, HotkeyCommand::TogglePreviews),
        (7, HotkeyCommand::SwitchProfile("Mining".to_string())),
    ];
    for mode in [
        LoggedOutUnidentifiedCycleMode::SeparateHotkeys,
        LoggedOutUnidentifiedCycleMode::AppendToGroups,
    ] {
        config.profile.hotkey_logged_out_unidentified_cycle_mode = mode;
        let listed: Vec<_> = shortcuts(&config)
            .into_iter()
            .map(|shortcut| (shortcut.binding.key_code, shortcut.command))
            .collect();
        assert_eq!(listed, expected);
    }

    config.profile.hotkey_logged_out_unidentified_cycle_forward = None;
    expected.remove(2);
    assert_eq!(shortcuts(&config).len(), expected.len());
}

#[test]
fn sources_that_share_a_shortcut_take_turns() {
    use crate::config::profile::CustomWindowRule;
    let shared = HotkeyBinding::new(59, true, false, false, false);
    let own = HotkeyBinding::new(60, false, false, false, false);
    let custom = |alias: &str, hotkey| -> CustomWindowRule {
        let rule = serde_json::json!({ "alias": alias, "hotkey": hotkey });
        serde_json::from_value(rule).unwrap()
    };
    let config = DaemonConfig {
        profile: Profile {
            character_hotkeys: HashMap::from([("Alice".into(), shared.clone())]),
            custom_windows: vec![
                custom("Browser", Some(shared.clone())),
                custom("Notes", Some(own.clone())),
                custom("Chat", None),
            ],
            ..Profile::default()
        },
        profile_hotkeys: HashMap::new(),
        runtime_hidden: false,
    };
    let listed = shortcuts(&config);
    let sources_of = |binding| {
        let shortcut = listed.iter().find(|shortcut| shortcut.binding == binding);
        shortcut.map(|shortcut| shortcut.command.clone())
    };
    assert_eq!(
        sources_of(shared),
        Some(HotkeyCommand::ActivateSources(vec![
            SourceIdentity::eve("Alice"),
            SourceIdentity::custom("Browser"),
        ]))
    );
    assert_eq!(
        sources_of(own),
        Some(HotkeyCommand::ActivateSources(vec![
            SourceIdentity::custom("Notes")
        ]))
    );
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
fn a_restarted_daemon_knows_a_logged_out_client_and_what_was_skipped() {
    use x11rb::wrapper::ConnectionExt as _;

    let (conn, screen) = x11rb::connect(None).unwrap();
    let screen = &conn.setup().roots[screen];
    let atoms = crate::x11::CachedAtoms::new(&conn).unwrap();
    let window = conn.generate_id().unwrap();
    conn.create_window(
        screen.root_depth,
        window,
        screen.root,
        0,
        0,
        300,
        200,
        0,
        WindowClass::INPUT_OUTPUT,
        screen.root_visual,
        &CreateWindowAux::new(),
    )
    .unwrap();
    let title = |title: &str| {
        let property = AtomEnum::WM_NAME;
        conn.change_property8(
            PropMode::REPLACE,
            window,
            property,
            AtomEnum::STRING,
            title.as_bytes(),
        )
        .unwrap()
        .check()
        .unwrap();
    };
    title("EVE - Alice");
    conn.map_window(window).unwrap();
    let list = atoms.net_client_list;
    conn.change_property32(
        PropMode::REPLACE,
        screen.root,
        list,
        AtomEnum::WINDOW,
        &[window],
    )
    .unwrap()
    .check()
    .unwrap();

    // Runs a daemon until it is ready, and returns what it found and what it leaves.
    let run = |memory: SessionMemory| {
        let (daemon, (config_tx, status_rx)) = launch_daemon();
        let config = Box::new(DaemonConfig {
            profile: Profile::default(),
            profile_hotkeys: HashMap::new(),
            runtime_hidden: false,
        });
        config_tx
            .send(ConfigMessage::InitialConfig(config, memory))
            .unwrap();
        let mut found = Vec::new();
        loop {
            match status_rx.recv().unwrap() {
                DaemonMessage::CharacterDetected { name, .. } => found.push(name),
                DaemonMessage::Heartbeat => config_tx.send(ConfigMessage::Shutdown).unwrap(),
                DaemonMessage::SessionMemory(memory) => {
                    daemon.join().unwrap().unwrap();
                    return (found, memory);
                }
                _ => {}
            }
        }
    };
    let skipped = std::collections::HashSet::from([SourceIdentity::eve("Bob")]);
    let expected = SessionMemory {
        characters: HashMap::from([(window, "Alice".to_string())]),
        skipped: skipped.clone(),
    };
    let (found, memory) = run(SessionMemory {
        skipped,
        ..SessionMemory::default()
    });
    assert_eq!(found, ["Alice"]);
    assert_eq!(memory, expected);

    title("EVE");
    let (found, memory) = run(memory);
    // Its settings were deleted meanwhile, and a login screen must not bring them back.
    assert_eq!(found, Vec::<String>::new());
    assert_eq!(memory, expected);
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
                *events.cycle_state = CycleState::new(&events.daemon_config.profile).unwrap();
                let alice = SourceIdentity::eve("Alice");
                events
                    .sources
                    .register(10, TrackedSource::from(alice.clone()));
                events.sources.register(20, TrackedSource::eve(""));
                events.sources.register(30, TrackedSource::eve(""));
                events
                    .sources
                    .register(40, TrackedSource::logged_out_after("Bob"));
                let mut run = |command| {
                    let target = handle_command(events, &command, None);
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
                    run(HotkeyCommand::CycleUnidentified(CycleDirection::Forward)),
                    Some((20, None))
                );
                assert_eq!(
                    run(HotkeyCommand::CycleUnidentified(CycleDirection::Forward)),
                    Some((30, None))
                );
                assert_eq!(
                    run(HotkeyCommand::CycleUnidentified(CycleDirection::Forward)),
                    Some((20, None))
                );
                assert_eq!(
                    run(HotkeyCommand::CycleUnidentified(CycleDirection::Backward)),
                    Some((30, None))
                );
                let group = events.daemon_config.profile.cycle_groups[0].name.clone();
                for (command, unidentified_window) in [
                    (cycle_command(&group, CycleDirection::Forward), 20),
                    (cycle_command(&group, CycleDirection::Backward), 30),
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
                    assert_eq!(handle_command(events, &command, None), expected);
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
    let mut cycle = CycleState::new(&profile).unwrap();
    let mut sources = SourceRegistry::default();
    sources.register(1, TrackedSource::eve("Alice"));
    sources.register(2, TrackedSource::eve("Bob"));
    assert_eq!(
        cycle.cycle_group(&sources, "Fleet", CycleDirection::Forward),
        Some((1, Some(SourceIdentity::eve("Alice"))))
    );
    assert_eq!(
        cycle.cycle_group(&sources, "Other", CycleDirection::Forward),
        Some((2, Some(SourceIdentity::eve("Bob"))))
    );
    for invalid in ["Fleet", "fleet", "", " Fleet "] {
        profile.cycle_groups[1].name = invalid.into();
        assert!(<CycleState>::new(&profile).is_err());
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
        cycle_state: &mut CycleState::new(&config.profile).unwrap(),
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
            let identity = super::super::window_detection::WindowIdentity::new_eve("Alice".into());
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
        handle_command(events, &HotkeyCommand::ToggleSkip, focused),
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
                    events
                        .cycle_state
                        .cycle_group(events.sources, &group, CycleDirection::Forward),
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
                events
                    .cycle_state
                    .cycle_group(events.sources, &group, CycleDirection::Forward),
                Some((eve, Some(alice.clone())))
            );
            toggle(events);
            assert!(!events.cycle_state.is_skipped(Some(&custom_alice)));

            // Remembered identity works independently of the logged-out cycling option.
            assert!(!events.daemon_config.profile.hotkey_logged_out_cycle);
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
                let mut thumbnail = Thumbnail::new(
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
        let mut cycle = CycleState::new(&config.profile).unwrap();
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
        cycle.set_current_by_window_with_identity(&sources, a, Some(&SourceIdentity::eve("Alice")));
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
                                    command: cycle_command(&group, CycleDirection::Forward),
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
                    hotkey_rx,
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
            command: cycle_command("missing", CycleDirection::Forward),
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
        let mut cycle = CycleState::new(&config.profile).unwrap();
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
                    hotkey_rx,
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
            *events.group_drag_state =
                GroupDragState::SuppressingRelease(crate::daemon::group_drag::ChordButtons::Right);
            handle_command(events, &HotkeyCommand::TogglePreviews, None);
            assert!(
                events
                    .group_drag_state
                    .consume_suppressed_release(crate::common::constants::mouse::BUTTON_RIGHT)
            );
        })
    });
}
