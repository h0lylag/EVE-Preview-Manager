//! Runs the built Manager and its real daemon on an isolated X server.
//!
//! ```sh
//! cargo build --locked --all-features
//! xvfb-run -a -s "-screen 0 1280x800x24 -nolisten tcp -noreset" \
//!   env EPM_X11_TESTS=1 EPM_TEST_BINARY="$PWD/target/debug/eve-preview-manager" timeout 180s \
//!   cargo test --locked --all-features real_processes -- --ignored --test-threads=1
//! ```

use super::*;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus};
use std::time::{Duration, Instant};
use x11rb::connection::Connection as _;
use x11rb::protocol::xproto::{
    AtomEnum, ClientMessageEvent, ConnectionExt as _, CreateWindowAux, EventMask, PropMode, Window,
    WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

/// The X server and the directories that every process of one test shares.
struct Desktop {
    binary: PathBuf,
    dir: tempfile::TempDir,
    conn: RustConnection,
    root: Window,
}

impl Desktop {
    /// `None` when no built binary was supplied, as in the general display test run.
    fn new() -> Option<Self> {
        let binary = std::env::var_os("EPM_TEST_BINARY")?.into();
        assert_eq!(std::env::var("EPM_X11_TESTS").as_deref(), Ok("1"));
        let (conn, screen) = x11rb::connect(None).expect("connect to isolated Xvfb");
        let root = conn.setup().roots[screen].root;
        let desktop = Self {
            binary,
            dir: tempfile::tempdir().unwrap(),
            conn,
            root,
        };
        assert_eq!(
            desktop.windows_in(root, "_NET_CLIENT_LIST"),
            None,
            "this X server has a window manager; these tests need an isolated one"
        );
        for name in ["home", "run", "tmp", "config"] {
            std::fs::create_dir(desktop.dir.path().join(name)).unwrap();
        }
        Some(desktop)
    }

    fn atom(&self, name: &str) -> u32 {
        let cookie = self.conn.intern_atom(false, name.as_bytes()).unwrap();
        cookie.reply().unwrap().atom
    }

    /// A 32-bit property, or `None` when the window lacks it or is gone.
    fn windows_in(&self, window: Window, property: &str) -> Option<Vec<u32>> {
        let property = self.atom(property);
        let cookie = self
            .conn
            .get_property(false, window, property, AtomEnum::ANY, 0, 64)
            .unwrap();
        Some(cookie.reply().ok()?.value32()?.collect())
    }

    /// Stand in for the window manager's list of application windows.
    fn publish_clients(&self, clients: &[Window]) {
        let list = self.atom("_NET_CLIENT_LIST");
        self.conn
            .change_property32(
                PropMode::REPLACE,
                self.root,
                list,
                AtomEnum::WINDOW,
                clients,
            )
            .unwrap()
            .check()
            .unwrap();
    }

    fn eve_client(&self, pilot: &str) -> Window {
        let window = self.conn.generate_id().unwrap();
        let aux = CreateWindowAux::new();
        let class = WindowClass::INPUT_OUTPUT;
        self.conn
            .create_window(0, window, self.root, 0, 0, 500, 400, 0, class, 0, &aux)
            .unwrap()
            .check()
            .unwrap();
        for (property, value) in [
            (AtomEnum::WM_NAME, format!("EVE - {pilot}")),
            (AtomEnum::WM_CLASS, "instance\0eve\0".to_string()),
        ] {
            self.conn
                .change_property8(
                    PropMode::REPLACE,
                    window,
                    property,
                    AtomEnum::STRING,
                    value.as_bytes(),
                )
                .unwrap()
                .check()
                .unwrap();
        }
        self.conn.map_window(window).unwrap().check().unwrap();
        window
    }

    fn config_path(&self) -> PathBuf {
        self.dir.path().join("config/config.json")
    }

    fn has_saved_pilot(&self, pilot: &str) -> Option<()> {
        let config = Config::read_from(&self.config_path()).ok()?;
        config.profiles[0]
            .character_thumbnails
            .contains_key(pilot)
            .then_some(())
    }

    fn launch(&self, name: &str) -> Manager {
        let dir = self.dir.path();
        let log = dir.join(name);
        let output = std::fs::File::create(&log).unwrap();
        let child = Command::new(&self.binary)
            .env("HOME", dir.join("home"))
            .env("XDG_CONFIG_HOME", dir.join("home"))
            .env("XDG_RUNTIME_DIR", dir.join("run"))
            .env("TMPDIR", dir.join("tmp"))
            .env("EVE_PREVIEW_MANAGER_CONFIG_DIR", dir.join("config"))
            // No bus, so the tray cannot reach the desktop running the tests.
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
            .env("NO_COLOR", "1")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("FLATPAK_ID")
            .env_remove("RUST_LOG")
            .stdout(output.try_clone().unwrap())
            .stderr(output)
            .spawn()
            .unwrap();
        Manager { child, log }
    }

    fn window_of(&self, manager: &Manager) -> Window {
        manager.wait_for("its window", || {
            let tree = self.conn.query_tree(self.root).unwrap().reply().unwrap();
            tree.children.into_iter().find(|window| {
                self.windows_in(*window, "_NET_WM_PID") == Some(vec![manager.child.id()])
                    && self.windows_in(*window, "WM_PROTOCOLS").is_some()
            })
        })
    }

    /// Close the window as a user would and return how the process ended.
    fn close(&self, manager: &mut Manager) -> ExitStatus {
        let window = self.window_of(manager);
        let message = ClientMessageEvent::new(
            32,
            window,
            self.atom("WM_PROTOCOLS"),
            [self.atom("WM_DELETE_WINDOW"), 0, 0, 0, 0],
        );
        self.conn
            .send_event(false, window, EventMask::NO_EVENT, message)
            .unwrap()
            .check()
            .unwrap();
        let deadline = Instant::now() + LIMIT;
        loop {
            if let Some(status) = manager.child.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "no exit\n{}", manager.log());
            std::thread::sleep(POLL);
        }
    }

    fn leftover_endpoints(&self) -> usize {
        let entries = std::fs::read_dir(self.dir.path().join("tmp")).unwrap();
        entries.count()
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        let list = self.atom("_NET_CLIENT_LIST");
        let _ = self.conn.delete_property(self.root, list);
        let _ = self.conn.flush();
    }
}

const LIMIT: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_millis(25);

struct Manager {
    child: Child,
    log: PathBuf,
}

impl Manager {
    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn wait_for<T>(&self, what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
        let deadline = Instant::now() + LIMIT;
        loop {
            if let Some(found) = probe() {
                return found;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}\n{}",
                self.log()
            );
            std::thread::sleep(POLL);
        }
    }

    /// Its child processes, including any that exited and were not reaped.
    fn children(&self) -> Vec<u32> {
        let parent = self.child.id().to_string();
        std::fs::read_dir("/proc")
            .unwrap()
            .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
            .filter(|pid: &u32| {
                std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
                    // pid (name) state parent ...; the name may contain anything.
                    let fields = stat.rsplit(')').next().unwrap_or_default();
                    fields.split_whitespace().nth(1) == Some(parent.as_str())
                })
            })
            .collect()
    }
}

impl Drop for Manager {
    /// Only a failing test gets here with a live process. Its daemon loses the IPC channel
    /// and exits by itself.
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
#[ignore = "requires isolated Xvfb, EPM_X11_TESTS=1 and EPM_TEST_BINARY"]
fn sources_are_saved_and_a_second_launch_and_an_outside_edit_survive_the_exit() {
    let Some(desktop) = Desktop::new() else {
        return;
    };
    let before = desktop.eve_client("Before");
    desktop.publish_clients(&[before]);
    let mut manager = desktop.launch("first.log");
    manager.wait_for("the pilot that was already open", || {
        desktop.has_saved_pilot("Before")
    });
    manager.wait_for("the daemon to be ready", || {
        manager.log().contains("Previews are running").then_some(())
    });
    let after = desktop.eve_client("After");
    desktop.publish_clients(&[before, after]);
    manager.wait_for("the pilot that opened later", || {
        desktop.has_saved_pilot("After")
    });
    let daemon = manager.children();
    assert_eq!(daemon.len(), 1, "{}", manager.log());

    let mut second = desktop.launch("second.log");
    desktop.window_of(&second);
    assert!(second.children().is_empty(), "{}", second.log());
    assert!(desktop.close(&mut second).success(), "{}", second.log());
    assert_eq!(manager.children(), daemon, "{}", manager.log());

    let mut edited = Config::read_from(&desktop.config_path()).unwrap();
    edited.profiles[0].profile_description = "edited elsewhere".into();
    edited.save_to(&desktop.config_path()).unwrap();

    assert!(desktop.close(&mut manager).success(), "{}", manager.log());
    assert!(!std::path::Path::new(&format!("/proc/{}", daemon[0])).exists());
    assert_eq!(desktop.leftover_endpoints(), 0);
    let saved = Config::read_from(&desktop.config_path()).unwrap();
    assert_eq!(saved.profiles, edited.profiles);
}

#[test]
#[ignore = "requires isolated Xvfb, EPM_X11_TESTS=1 and EPM_TEST_BINARY"]
fn a_daemon_that_cannot_start_is_reported_as_a_failure_and_reaped() {
    let Some(desktop) = Desktop::new() else {
        return;
    };
    // The daemon cannot read a list of clients that is not made of window ids.
    let list = desktop.atom("_NET_CLIENT_LIST");
    desktop
        .conn
        .change_property8(
            PropMode::REPLACE,
            desktop.root,
            list,
            AtomEnum::WINDOW,
            b"x",
        )
        .unwrap()
        .check()
        .unwrap();
    let mut manager = desktop.launch("manager.log");
    manager.wait_for("the failure report", || {
        let log = manager.log();
        (log.contains("Daemon exited unexpectedly") && log.contains("exit=Some(1)")).then_some(())
    });
    let reason = "Daemon Error: The daemon failed: Failed to get initial list";
    manager.wait_for("the reason", || {
        manager.log().contains(reason).then_some(())
    });
    assert!(manager.children().is_empty(), "{}", manager.log());
    assert!(desktop.close(&mut manager).success(), "{}", manager.log());
    assert_eq!(desktop.leftover_endpoints(), 0);
}
