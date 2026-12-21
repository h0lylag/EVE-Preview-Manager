//! D-Bus object the KWin script talks to.
//!
//! The script calls `Hello` and `Event` on the daemon's unique bus name. The daemon pushes
//! scenes back with the `Scene` signal, addressed to KWin alone. A running KWin script
//! cannot receive method calls, so the signal is the only way in.

use tokio::sync::{mpsc, watch};
use tracing::warn;
use zbus::names::{BusName, UniqueName};
use zbus::object_server::SignalEmitter;
use zbus::{Connection, fdo, interface};

use super::protocol::{Hello, PROTOCOL_VERSION, ScriptEvent};

pub(super) const OBJECT_PATH: &str = "/com/evepreview/Manager/KWin";
pub(super) const INTERFACE: &str = "com.evepreview.Manager.KWin1";

/// Script traffic forwarded to the daemon loop.
#[derive(Debug)]
pub(super) enum BridgeEvent {
    Hello(Hello),
    Event(ScriptEvent),
}

pub(super) struct Bridge {
    events: mpsc::Sender<BridgeEvent>,
    /// Latest scene JSON, returned from `Hello`.
    scene: watch::Receiver<String>,
}

impl Bridge {
    pub fn new(events: mpsc::Sender<BridgeEvent>, scene: watch::Receiver<String>) -> Self {
        Self { events, scene }
    }

    async fn forward(&self, event: BridgeEvent) -> fdo::Result<()> {
        self.events
            .send(event)
            .await
            .map_err(|_| fdo::Error::Failed("daemon is shutting down".to_string()))
    }
}

// Without `spawn = false` every call gets its own task, and events could change order.
#[interface(name = "com.evepreview.Manager.KWin1", spawn = false)]
impl Bridge {
    /// Register a freshly started script and return the current scene.
    async fn hello(&self, payload: String) -> fdo::Result<String> {
        let hello: Hello = serde_json::from_str(&payload)
            .map_err(|error| fdo::Error::InvalidArgs(format!("invalid Hello payload: {error}")))?;
        if hello.protocol != PROTOCOL_VERSION {
            return Err(fdo::Error::NotSupported(format!(
                "script protocol {} does not match daemon protocol {PROTOCOL_VERSION}",
                hello.protocol
            )));
        }
        // Clone before forwarding: the loop may publish a newer scene meanwhile, which then
        // arrives as a signal the script can order by sequence number.
        let scene = self.scene.borrow().clone();
        self.forward(BridgeEvent::Hello(hello)).await?;
        Ok(scene)
    }

    /// One notification from the script.
    async fn event(&self, payload: String) -> fdo::Result<()> {
        let event: ScriptEvent = serde_json::from_str(&payload).map_err(|error| {
            warn!(error = %error, payload = %payload, "Ignoring unreadable KWin script event");
            fdo::Error::InvalidArgs(format!("invalid Event payload: {error}"))
        })?;
        self.forward(BridgeEvent::Event(event)).await
    }

    /// A new scene for the script.
    #[zbus(signal)]
    async fn scene(emitter: &SignalEmitter<'_>, scene: &str) -> zbus::Result<()>;

    /// One-shot actions for the script, as a JSON array.
    #[zbus(signal)]
    async fn commands(emitter: &SignalEmitter<'_>, commands: &str) -> zbus::Result<()>;
}

/// Send a scene to the KWin instance that owns `kwin`.
pub(super) async fn emit_scene(
    conn: &Connection,
    kwin: &UniqueName<'_>,
    scene: &str,
) -> zbus::Result<()> {
    let emitter =
        SignalEmitter::new(conn, OBJECT_PATH)?.set_destination(BusName::Unique(kwin.as_ref()));
    Bridge::scene(&emitter, scene).await
}

/// Send one-shot commands to the KWin instance that owns `kwin`.
pub(super) async fn emit_commands(
    conn: &Connection,
    kwin: &UniqueName<'_>,
    commands: &str,
) -> zbus::Result<()> {
    let emitter =
        SignalEmitter::new(conn, OBJECT_PATH)?.set_destination(BusName::Unique(kwin.as_ref()));
    Bridge::commands(&emitter, commands).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::object_server::Interface;

    #[test]
    fn interface_name_matches_the_constant_the_script_uses() {
        assert_eq!(Bridge::name().as_str(), INTERFACE);
    }
}
