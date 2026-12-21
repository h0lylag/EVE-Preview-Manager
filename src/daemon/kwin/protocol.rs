//! JSON messages exchanged with the KWin script.
//!
//! Every D-Bus payload is one JSON string, so the QML side only needs `JSON.parse` and
//! `JSON.stringify`, and fields can be added without changing D-Bus signatures.

use serde::{Deserialize, Serialize};

/// Bumped whenever the script and the daemon stop understanding each other.
pub(super) const PROTOCOL_VERSION: u32 = 1;

/// First call from a freshly started script.
#[derive(Debug, Deserialize)]
pub(super) struct Hello {
    pub protocol: u32,
    pub windows: Vec<WindowInfo>,
}

/// A KWin window as the script reports it.
#[derive(Debug, Clone, Deserialize)]
pub(super) struct WindowInfo {
    /// KWin `internalId`, formatted as `{uuid}`.
    pub id: String,
    pub caption: String,
}

/// Later notifications from the script.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub(super) enum ScriptEvent {
    WindowAdded {
        window: WindowInfo,
    },
    WindowRemoved {
        id: String,
    },
    /// The script applied the scene with this sequence number.
    SceneApplied {
        seq: u64,
    },
}

/// Everything the script should show. Sent whole on every change.
#[derive(Debug, Serialize)]
pub(super) struct Scene {
    pub seq: u64,
}

impl Scene {
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("scene serializes to JSON")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hello_parses_window_list() {
        let hello: Hello = serde_json::from_str(
            r#"{"protocol":1,"windows":[{"id":"{a}","caption":"EVE - Pilot"}]}"#,
        )
        .unwrap();
        assert_eq!(hello.protocol, 1);
        assert_eq!(hello.windows.len(), 1);
        assert_eq!(hello.windows[0].caption, "EVE - Pilot");
    }

    #[test]
    fn events_parse_by_type_tag() {
        let added: ScriptEvent =
            serde_json::from_str(r#"{"type":"windowAdded","window":{"id":"{a}","caption":"EVE"}}"#)
                .unwrap();
        assert!(matches!(added, ScriptEvent::WindowAdded { window } if window.id == "{a}"));

        let removed: ScriptEvent =
            serde_json::from_str(r#"{"type":"windowRemoved","id":"{a}"}"#).unwrap();
        assert!(matches!(removed, ScriptEvent::WindowRemoved { id } if id == "{a}"));

        let applied: ScriptEvent =
            serde_json::from_str(r#"{"type":"sceneApplied","seq":7}"#).unwrap();
        assert!(matches!(applied, ScriptEvent::SceneApplied { seq: 7 }));
    }

    #[test]
    fn unknown_event_type_is_an_error() {
        assert!(serde_json::from_str::<ScriptEvent>(r#"{"type":"later"}"#).is_err());
    }

    #[test]
    fn scene_serializes_sequence() {
        assert_eq!(Scene { seq: 3 }.to_json(), r#"{"seq":3}"#);
    }
}
