//! D-Bus object the KWin script talks to.
//!
//! The script calls `Hello` and `Event` on the daemon's unique bus name. The daemon pushes
//! scenes back with the `Scene` signal, addressed to KWin alone. A running KWin script
//! cannot receive method calls, so the signal is the only way in.

use tokio::sync::{mpsc, watch};
use tracing::{debug, warn};
use zbus::message::Header;
use zbus::names::{BusName, OwnedUniqueName, UniqueName};
use zbus::object_server::SignalEmitter;
use zbus::{Connection, fdo, interface};

use super::protocol::{EventMessage, Hello, PROTOCOL_VERSION, ScriptEvent};

pub(super) const OBJECT_PATH: &str = "/com/evepreview/Manager/KWin";
pub(super) const INTERFACE: &str = "com.evepreview.Manager.KWin1";

/// The one script the daemon listens to. All scripts in a KWin call from KWin's own bus
/// name, so it takes both fields to tell them apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Peer {
    /// Current owner of `org.kde.KWin`; `None` while KWin is away.
    pub kwin: Option<OwnedUniqueName>,
    /// Counts script loads, so an earlier script cannot pass for the current one.
    pub generation: u32,
}

/// Script traffic forwarded to the daemon loop.
#[derive(Debug)]
pub(super) enum BridgeEvent {
    Hello(Hello),
    Event(ScriptEvent),
}

/// An accepted event and its sender. The daemon loop compares the sender again, because
/// the script may have been replaced while the event waited.
#[derive(Debug)]
pub(super) struct QueuedEvent {
    pub from: Peer,
    pub event: BridgeEvent,
}

pub(super) struct Bridge {
    events: mpsc::Sender<QueuedEvent>,
    /// Latest scene JSON, returned from `Hello`.
    scene: watch::Receiver<String>,
    peer: watch::Receiver<Peer>,
}

impl Bridge {
    pub fn new(
        events: mpsc::Sender<QueuedEvent>,
        scene: watch::Receiver<String>,
        peer: watch::Receiver<Peer>,
    ) -> Self {
        Self {
            events,
            scene,
            peer,
        }
    }

    /// The current script, if the call comes from the KWin that runs it.
    fn peer_for(&self, sender: Option<&UniqueName<'_>>) -> fdo::Result<Peer> {
        let peer = self.peer.borrow();
        let kwin = peer.kwin.as_ref().map(|name| name.as_str());
        if kwin.is_none() || sender.map(|name| name.as_str()) != kwin {
            debug!(
                ?sender,
                ?kwin,
                "Rejecting a KWin bridge call from elsewhere"
            );
            return Err(fdo::Error::AccessDenied(
                "only KWin may call this interface".to_string(),
            ));
        }
        Ok(peer.clone())
    }

    async fn forward(&self, from: Peer, generation: u32, event: BridgeEvent) -> fdo::Result<()> {
        if from.generation != generation {
            debug!(
                generation,
                current = from.generation,
                "Rejecting a call from a replaced KWin script"
            );
            return Err(fdo::Error::AccessDenied(
                "this script has been replaced".to_string(),
            ));
        }
        self.events
            .send(QueuedEvent { from, event })
            .await
            .map_err(|_| fdo::Error::Failed("daemon is shutting down".to_string()))
    }
}

// Without `spawn = false` every call gets its own task, and events could change order.
#[interface(name = "com.evepreview.Manager.KWin1", spawn = false)]
impl Bridge {
    /// Register a freshly started script and return the current scene.
    async fn hello(
        &self,
        payload: String,
        #[zbus(header)] header: Header<'_>,
    ) -> fdo::Result<String> {
        let peer = self.peer_for(header.sender())?;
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
        self.forward(peer, hello.generation, BridgeEvent::Hello(hello))
            .await?;
        Ok(scene)
    }

    /// One notification from the script.
    async fn event(&self, payload: String, #[zbus(header)] header: Header<'_>) -> fdo::Result<()> {
        let peer = self.peer_for(header.sender())?;
        let message: EventMessage = serde_json::from_str(&payload).map_err(|error| {
            warn!(error = %error, payload = %payload, "Ignoring unreadable KWin script event");
            fdo::Error::InvalidArgs(format!("invalid Event payload: {error}"))
        })?;
        self.forward(peer, message.generation, BridgeEvent::Event(message.event))
            .await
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

    const EVENT: ScriptEvent = ScriptEvent::SceneApplied { seq: 1 };

    /// A bridge for the script `(kwin, generation)`, and what it forwards.
    fn bridge(kwin: Option<&str>, generation: u32) -> (Bridge, mpsc::Receiver<QueuedEvent>) {
        let kwin = kwin.map(|name| OwnedUniqueName::try_from(name).unwrap());
        let (events_tx, events) = mpsc::channel(4);
        let (_, scene) = watch::channel(String::new());
        let (_, peer) = watch::channel(Peer { kwin, generation });
        (Bridge::new(events_tx, scene, peer), events)
    }

    #[test]
    fn only_the_current_kwin_may_call() {
        let kwin = UniqueName::try_from(":1.7").unwrap();
        let other = UniqueName::try_from(":1.8").unwrap();

        let (running, _events) = bridge(Some(":1.7"), 2);
        assert_eq!(running.peer_for(Some(&kwin)).unwrap().generation, 2);
        for sender in [Some(&other), None] {
            assert!(matches!(
                running.peer_for(sender),
                Err(fdo::Error::AccessDenied(_))
            ));
        }

        let (away, _events) = bridge(None, 2);
        for sender in [Some(&kwin), None] {
            assert!(away.peer_for(sender).is_err(), "{sender:?}");
        }
    }

    #[tokio::test]
    async fn only_the_current_generation_is_forwarded() {
        let kwin = UniqueName::try_from(":1.7").unwrap();
        let (bridge, mut events) = bridge(Some(":1.7"), 2);
        let peer = bridge.peer_for(Some(&kwin)).unwrap();
        for other in [1, 3] {
            let result = bridge
                .forward(peer.clone(), other, BridgeEvent::Event(EVENT))
                .await;
            assert!(matches!(result, Err(fdo::Error::AccessDenied(_))));
        }
        assert!(events.try_recv().is_err());

        bridge
            .forward(peer.clone(), 2, BridgeEvent::Event(EVENT))
            .await
            .unwrap();
        assert_eq!(events.try_recv().unwrap().from, peer);
    }
}
