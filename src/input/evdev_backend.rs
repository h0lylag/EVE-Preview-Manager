//! evdev hotkey backend
//!
//! Monitors input devices directly via /dev/input for low-latency hotkey detection.
//! Supports both keyboard keys and mouse buttons (including Mouse 4/5 side buttons).
//! Requires 'input' group membership to access raw input devices.
//!
//! This backend provides advanced features like:
//! - Cross-device modifier detection (Shift on keyboard + Mouse4 on mouse)
//! - Device-specific filtering
//! - Guaranteed global capture
//!
//! Security warning: Requires 'input' group membership, which allows ALL applications
//! to read keyboard and mouse input. Use only if you need the advanced features.

use anyhow::{Context, Result};
use evdev::{Device, EventType, KeyCode};
use ipc_channel::ipc::IpcSender;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use tokio::sync::mpsc::Sender;
use tracing::{debug, error, info, warn};
use x11rb::connection::Connection;
use x11rb::protocol::{Event, xproto::*};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use crate::common::constants::{input, paths, permissions};
use crate::common::ipc::DaemonMessage;
use crate::input::device_detection;
use crate::input::listener::{Shortcut, TimestampedCommand, report_input_problem};

/// Samples server time without consuming the daemon's X11 events.
/// Each device listener owns one connection and samples serially. Its unmapped
/// InputOnly window is not drawable and is destroyed on connection close under
/// X11's default DestroyAll close-down mode.
/// See X11 CreateWindow and Connection Close:
/// <https://www.x.org/releases/X11R7.7/doc/xproto/x11protocol.html>.
struct XTimestampSource {
    conn: RustConnection,
    window: Window,
    atom: Atom,
}

impl XTimestampSource {
    fn new() -> Result<Self> {
        let (conn, screen_number) =
            x11rb::connect(None).context("Failed to connect to X11 for evdev timestamps")?;
        let root = conn.setup().roots[screen_number].root;
        let window = conn.generate_id()?;
        conn.create_window(
            0,
            window,
            root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )?
        .check()
        .context("Failed to create evdev timestamp window")?;
        let atom = conn
            .intern_atom(false, b"_EPM_INPUT_TIMESTAMP")?
            .reply()
            .context("Failed to intern evdev timestamp atom")?
            .atom;
        Ok(Self { conn, window, atom })
    }

    fn timestamp(&self) -> Result<u32> {
        // ICCCM 2.1 documents this timestamp acquisition technique:
        // https://www.x.org/releases/X11R7.7/doc/xorg-docs/icccm/icccm.html
        // X11 PropertyNotify guarantees NewValue even for a zero-length append.
        // Checking the request also flushes it and prevents waiting for a notification
        // that will never arrive after a protocol error (e.g. a destroyed window).
        // Verified in pinned x11rb 0.14, src/rust_connection/mod.rs:
        // RustConnection::check_for_raw_error flushes and queues unrelated events.
        self.conn
            .change_property8(
                PropMode::APPEND,
                self.window,
                self.atom,
                AtomEnum::STRING,
                &[],
            )?
            .check()
            .context("Failed to request evdev X11 timestamp")?;
        loop {
            if let Event::PropertyNotify(event) = self
                .conn
                .wait_for_event()
                .context("Failed to read evdev X11 timestamp")?
                && event.window == self.window
                && event.atom == self.atom
                && event.state == Property::NEW_VALUE
            {
                return Ok(event.time);
            }
        }
    }
}

/// Listen for the shortcuts with one thread for each input device that `selection` names, if any.
pub fn spawn(
    sender: Sender<TimestampedCommand>,
    shortcuts: Vec<Shortcut>,
    selection: Option<&str>,
    status_tx: &IpcSender<DaemonMessage>,
) -> Result<()> {
    let Some(selection) = selection else {
        info!("No input device selected, hotkey listener disabled");
        return Ok(());
    };
    if !check_permissions() {
        anyhow::bail!("input devices cannot be read");
    }

    let devices = device_detection::find_all_input_devices_with_paths()?;
    // A modifier can be held on one device while the key is pressed on another, such as Shift on
    // the keyboard with a mouse button, so every thread asks all devices for held modifiers.
    let all_device_paths: Arc<[PathBuf]> = devices.iter().map(|(_, path)| path.clone()).collect();
    let devices = select_devices(devices, selection, &shortcuts)?;
    let shortcuts: Arc<[Shortcut]> = shortcuts.into();
    debug!(
        shortcuts = shortcuts.len(),
        devices = devices.len(),
        "Starting hotkey listeners"
    );

    for (device, device_path) in devices {
        let sender = sender.clone();
        let shortcuts = Arc::clone(&shortcuts);
        let all_device_paths = Arc::clone(&all_device_paths);
        let status_tx = status_tx.clone();
        thread::spawn(move || {
            let name = device.name().unwrap_or("an input device").to_string();
            debug!(device = %name, path = %device_path.display(), "Hotkey listener started");
            if let Err(e) = listen_for_hotkeys(device, sender, &shortcuts, &all_device_paths) {
                report_input_problem(
                    &status_tx,
                    format!("Shortcuts from {name} stopped working: {e:#}"),
                );
            }
        });
    }
    Ok(())
}

/// The devices to listen on: "all", "auto" for the ones the shortcuts were recorded on, or the
/// id of a single device, which older configurations contain.
fn select_devices(
    mut devices: Vec<(Device, PathBuf)>,
    selection: &str,
    shortcuts: &[Shortcut],
) -> Result<Vec<(Device, PathBuf)>> {
    match selection {
        "all" => info!("Listening on all input devices"),
        "auto" => {
            let recorded_on: HashSet<&String> = shortcuts
                .iter()
                .flat_map(|shortcut| &shortcut.binding.source_devices)
                .collect();
            let is_recorded_on =
                |path: &Path| recorded_on.contains(&device_detection::extract_device_id(path));
            if devices.iter().any(|(_, path)| is_recorded_on(path)) {
                info!(devices = ?recorded_on, "Listening on the devices the hotkeys were recorded on");
                devices.retain(|(_, path)| is_recorded_on(path));
            } else {
                warn!(devices = ?recorded_on, "No device the hotkeys were recorded on is present, listening on all devices");
            }
        }
        device_id => {
            let by_id_path = Path::new("/dev/input/by-id").join(device_id);
            let selected = by_id_path
                .canonicalize()
                .with_context(|| format!("Failed to resolve device {}", by_id_path.display()))?;
            info!(device_id, path = %selected.display(), "Listening on one input device");
            devices.retain(|(_, path)| path.canonicalize().is_ok_and(|path| path == selected));
            if devices.is_empty() {
                anyhow::bail!("Selected device {device_id} not found or not accessible");
            }
        }
    }
    Ok(devices)
}

/// Event loop processing raw input events from a single device, handling key presses and state tracking
fn listen_for_hotkeys(
    mut device: Device,
    sender: Sender<TimestampedCommand>,
    shortcuts: &[Shortcut],
    all_device_paths: &[PathBuf],
) -> Result<()> {
    let timestamp_source = XTimestampSource::new()?;
    loop {
        let events = device.fetch_events().context("Failed to fetch events")?;

        let mut potential_hotkey_presses = Vec::new();

        // Collect potential hotkey presses (non-modifier keys)
        for event in events {
            if event.event_type() != EventType::KEY {
                continue;
            }

            let key_code = event.code();
            let pressed = event.value() == input::KEY_PRESS;

            debug!(key_code = key_code, value = event.value(), "Key event");

            let is_bound = |shortcut: &Shortcut| shortcut.binding.key_code == key_code;
            if pressed && shortcuts.iter().any(is_bound) {
                potential_hotkey_presses.push(key_code);
            }
        }

        // For each potential hotkey, query current modifier state from ALL devices
        for key_code in potential_hotkey_presses {
            // Query modifier state across all devices to handle cross-device hotkeys
            // (e.g., Shift held on keyboard + Mouse Button pressed on mouse)
            let mut ctrl_pressed = false;
            let mut shift_pressed = false;
            let mut alt_pressed = false;
            let mut super_pressed = false;

            for device_path in all_device_paths {
                if let Ok(dev) = Device::open(device_path)
                    && let Ok(key_state) = dev.get_key_state()
                {
                    ctrl_pressed |=
                        key_state.contains(KeyCode(29)) || key_state.contains(KeyCode(97));
                    shift_pressed |= key_state.contains(KeyCode(input::KEY_LEFTSHIFT))
                        || key_state.contains(KeyCode(input::KEY_RIGHTSHIFT));
                    alt_pressed |=
                        key_state.contains(KeyCode(56)) || key_state.contains(KeyCode(100));
                    super_pressed |=
                        key_state.contains(KeyCode(125)) || key_state.contains(KeyCode(126));
                }
            }

            let pressed = shortcuts.iter().find(|shortcut| {
                shortcut.binding.matches(
                    key_code,
                    ctrl_pressed,
                    shift_pressed,
                    alt_pressed,
                    super_pressed,
                )
            });
            if let Some(Shortcut { binding, command }) = pressed {
                debug!(binding = %binding.display_name(), ?command, "Hotkey pressed, sending command");
                // Raw evdev timestamps are not in the X server's clock domain.
                // Sample when handling the hotkey; this is not the original time
                // of an input event that was delayed before reaching this listener.
                let timestamp = timestamp_source.timestamp()?;
                debug!(timestamp, "Sending hotkey with X server timestamp");
                let timestamped_command = TimestampedCommand {
                    command: command.clone(),
                    timestamp,
                };
                sender
                    .blocking_send(timestamped_command)
                    .context("Failed to send hotkey command")?;
            }
        }
    }
}

/// Check if hotkeys are available (user has input group permissions)
fn check_permissions() -> bool {
    std::fs::read_dir(paths::DEV_INPUT).is_ok()
}

/// Print helpful error message if permissions missing
pub fn print_permission_error() {
    error!(path = %paths::DEV_INPUT, "Cannot access input devices");
    error!(group = %permissions::INPUT_GROUP, "Hotkeys require group membership");
    error!(command = %permissions::ADD_TO_INPUT_GROUP, "Add user to input group");
    error!("  Then log out and back in");
    warn!(continuing = true, "Continuing without hotkey support...");
}

/// List available input devices from /dev/input/by-id/
pub fn list_input_devices() -> Result<Vec<(String, String)>> {
    let by_id_path = "/dev/input/by-id";
    let mut devices = Vec::new();

    if !std::path::Path::new(by_id_path).exists() {
        return Ok(devices);
    }

    for entry in
        std::fs::read_dir(by_id_path).context(format!("Failed to read {} directory", by_id_path))?
    {
        let entry = entry?;
        let path = entry.path();

        if let Some(name) = path.file_name().and_then(|n| n.to_str())
            && name.contains("-event-")
            && let Ok(target) = std::fs::read_link(&path)
        {
            let absolute_path = if target.is_absolute() {
                target
            } else {
                std::path::Path::new(by_id_path)
                    .join(&target)
                    .canonicalize()?
            };

            if let Ok(device) = Device::open(&absolute_path)
                && let Some(keys) = device.supported_keys()
            {
                // Accept both keyboards (Tab key) and mice (left button)
                let is_keyboard = keys.contains(KeyCode(input::KEY_TAB));
                let is_mouse = keys.contains(KeyCode(input::BTN_LEFT));

                if is_keyboard || is_mouse {
                    let friendly_name = name
                        .replace("-event-kbd", "")
                        .replace("-event-mouse", "")
                        .replace("_", " ")
                        .replace("-", " ");

                    devices.push((name.to_string(), friendly_name));
                }
            }
        }
    }

    devices.sort_by(|a, b| a.1.cmp(&b.1));

    Ok(devices)
}

#[cfg(test)]
mod tests {
    //! Run on an isolated display, never the user's desktop:
    //! ```sh
    //! xvfb-run -a -s "-screen 0 1280x800x24 -nolisten tcp -noreset" \
    //!   env EPM_X11_TESTS=1 timeout 60s \
    //!   cargo test --locked --all-features input::evdev_backend::tests -- --ignored --test-threads=1
    //! ```
    use super::*;
    use crate::common::constants::x11;
    use crate::x11::{CachedAtoms, activate_window, refresh_pointer_state};

    fn timestamp_source() -> XTimestampSource {
        assert_eq!(
            std::env::var("EPM_X11_TESTS").as_deref(),
            Ok("1"),
            "run display tests with EPM_X11_TESTS=1 under isolated Xvfb"
        );
        XTimestampSource::new().unwrap()
    }

    #[test]
    #[ignore = "requires isolated Xvfb and EPM_X11_TESTS=1"]
    fn server_timestamps_transfer_focus_and_survive_activation_and_motion() {
        let source = timestamp_source();
        let (observer, screen_number) = x11rb::connect(None).unwrap();
        let screen = &observer.setup().roots[screen_number];
        let atoms = CachedAtoms::new(&observer).unwrap();
        let target = observer.generate_id().unwrap();
        observer
            .create_window(
                0,
                target,
                screen.root,
                0,
                0,
                100,
                100,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new().event_mask(EventMask::POINTER_MOTION),
            )
            .unwrap()
            .check()
            .unwrap();
        observer.map_window(target).unwrap().check().unwrap();
        observer
            .change_window_attributes(
                screen.root,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::SUBSTRUCTURE_NOTIFY),
            )
            .unwrap()
            .check()
            .unwrap();

        let mut timestamp = 0;
        for _ in 0..3 {
            // Let server time advance so reusing a previous sample fails the
            // last-focus-change check, rather than passing within one millisecond.
            std::thread::sleep(std::time::Duration::from_millis(2));
            observer
                .set_input_focus(InputFocus::PARENT, screen.root, x11rb::CURRENT_TIME)
                .unwrap()
                .check()
                .unwrap();
            timestamp = source.timestamp().unwrap();
            assert_ne!(timestamp, x11rb::CURRENT_TIME);
            assert_eq!(
                observer.get_input_focus().unwrap().reply().unwrap().focus,
                screen.root
            );
            observer
                .set_input_focus(InputFocus::PARENT, target, timestamp)
                .unwrap()
                .check()
                .unwrap();
            assert_eq!(
                observer.get_input_focus().unwrap().reply().unwrap().focus,
                target
            );
        }
        assert_eq!(
            source
                .conn
                .get_window_attributes(source.window)
                .unwrap()
                .reply()
                .unwrap()
                .map_state,
            MapState::UNMAPPED
        );

        activate_window(&source.conn, screen, &atoms, target, timestamp).unwrap();
        refresh_pointer_state(&source.conn, target, timestamp).unwrap();
        // Round trips fence both connections before draining the observer's events.
        source.conn.get_input_focus().unwrap().reply().unwrap();
        observer.get_input_focus().unwrap().reply().unwrap();
        let mut saw_activation = false;
        let mut saw_motion = false;
        while let Some(event) = observer.poll_for_event().unwrap() {
            match event {
                Event::ClientMessage(event) if event.type_ == atoms.net_active_window => {
                    assert_eq!(event.window, target);
                    assert_eq!(event.format, 32);
                    assert_eq!(
                        event.data.as_data32(),
                        [x11::ACTIVE_WINDOW_SOURCE_PAGER, timestamp, 0, 0, 0]
                    );
                    saw_activation = true;
                }
                Event::MotionNotify(event) if event.response_type & 0x80 != 0 => {
                    assert_eq!(event.event, target);
                    assert_eq!(event.time, timestamp);
                    saw_motion = true;
                }
                _ => {}
            }
        }
        assert!(saw_activation, "activation message was not delivered");
        assert!(saw_motion, "synthetic pointer refresh was not delivered");
    }

    #[test]
    #[ignore = "requires isolated Xvfb and EPM_X11_TESTS=1"]
    fn timestamp_filters_unrelated_events_and_cleans_up_its_window() {
        let source = timestamp_source();
        let (observer, _) = x11rb::connect(None).unwrap();
        observer
            .change_window_attributes(
                source.window,
                &ChangeWindowAttributesAux::new()
                    .event_mask(EventMask::PROPERTY_CHANGE | EventMask::STRUCTURE_NOTIFY),
            )
            .unwrap()
            .check()
            .unwrap();
        let noise = source
            .conn
            .intern_atom(false, b"_EPM_TEST_TIMESTAMP_NOISE")
            .unwrap()
            .reply()
            .unwrap()
            .atom;
        // Queue a wrong-atom NewValue and a correct-atom Deleted event. Neither
        // may supply the timestamp for the next request.
        source
            .conn
            .change_property8(
                PropMode::REPLACE,
                source.window,
                noise,
                AtomEnum::STRING,
                b"noise",
            )
            .unwrap()
            .check()
            .unwrap();
        source.timestamp().unwrap();
        source
            .conn
            .delete_property(source.window, source.atom)
            .unwrap()
            .check()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let timestamp = source.timestamp().unwrap();
        let property = observer
            .get_property(false, source.window, source.atom, AtomEnum::STRING, 0, 1)
            .unwrap()
            .reply()
            .unwrap();
        assert_eq!(property.value_len, 0);
        let mut last_timestamp = None;
        let mut saw_noise = false;
        while let Some(event) = observer.poll_for_event().unwrap() {
            if let Event::PropertyNotify(event) = event {
                saw_noise |= event.atom == noise;
                if event.atom == source.atom && event.state == Property::NEW_VALUE {
                    last_timestamp = Some(event.time);
                }
            }
        }
        assert!(
            saw_noise,
            "sampling must not drain another connection's events"
        );
        assert_eq!(last_timestamp, Some(timestamp));
        let helper = source.window;
        drop(source);
        let Event::DestroyNotify(event) = observer.wait_for_event().unwrap() else {
            panic!("closing timestamp connection must destroy its helper window");
        };
        assert_eq!(event.window, helper);
    }

    #[test]
    #[ignore = "requires isolated Xvfb and EPM_X11_TESTS=1"]
    fn destroyed_timestamp_window_returns_error_without_waiting_for_an_event() {
        let source = timestamp_source();
        source
            .conn
            .destroy_window(source.window)
            .unwrap()
            .check()
            .unwrap();
        assert!(source.timestamp().is_err());
    }
}
