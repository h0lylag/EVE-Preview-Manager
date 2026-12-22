//! JSON messages exchanged with the KWin script.
//!
//! Every D-Bus payload is one JSON string, so the QML side only needs `JSON.parse` and
//! `JSON.stringify`, and fields can be added without changing D-Bus signatures.

use serde::{Deserialize, Serialize};

/// Bumped whenever the script and the daemon stop understanding each other.
pub(super) const PROTOCOL_VERSION: u32 = 6;

/// First call from a freshly started script.
#[derive(Debug, Deserialize)]
pub(super) struct Hello {
    pub protocol: u32,
    /// Which load of the script this is.
    pub generation: u32,
    pub windows: Vec<WindowInfo>,
    /// KWin's active window, if any.
    pub active: Option<String>,
    /// The highest output scale.
    pub scale: f64,
}

/// What kind of client KWin manages the window for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum WindowKind {
    X11,
    Wayland,
    #[serde(other)]
    Other,
}

/// A KWin window as the script reports it.
#[derive(Debug, Clone, Deserialize)]
pub(super) struct WindowInfo {
    /// KWin `internalId`, formatted as `{uuid}`.
    pub id: String,
    pub caption: String,
    /// `resourceClass`: WM_CLASS for Xwayland windows, the app id for native ones.
    pub class: String,
    pub pid: i64,
    pub minimized: bool,
    pub x: f64,
    pub y: f64,
    pub kind: WindowKind,
}

/// A later notification and the script load that sent it.
#[derive(Debug, Deserialize)]
pub(super) struct EventMessage {
    pub generation: u32,
    #[serde(flatten)]
    pub event: ScriptEvent,
}

/// Later notifications from the script.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub(super) enum ScriptEvent {
    WindowAdded {
        window: WindowInfo,
    },
    /// Caption, class or minimized state changed.
    WindowChanged {
        window: WindowInfo,
    },
    WindowRemoved {
        id: String,
    },
    /// KWin activated a window, or none.
    Activated {
        id: Option<String>,
    },
    /// The script applied the scene with this sequence number.
    SceneApplied {
        seq: u64,
    },
    /// A click (press and release inside the preview) that was not a drag.
    Click {
        id: String,
        /// The preview's `PreviewScene::revision` when the button went down.
        revision: u32,
        button: MouseButton,
    },
    /// The user finished dragging a preview; `x`/`y` is where it was dropped.
    DragEnd {
        id: String,
        /// As for `Click`.
        revision: u32,
        x: f64,
        y: f64,
    },
    /// The script ran the `activate` command with this request number, whether or not KWin
    /// switched to the window. An `activated` event for the switch itself comes first.
    ActivateDone {
        request: u32,
    },
    /// The highest output scale changed.
    ScaleChanged {
        scale: f64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum MouseButton {
    Left,
    Right,
    Middle,
    #[serde(other)]
    Other,
}

/// One-shot actions for the script, sent with the `Commands` signal. Unlike the scene,
/// they must run once, so they are never part of the state `Hello` returns.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub(super) enum Command {
    /// Activate `id`; once KWin reports it active, minimize `minimize`. `activateDone`
    /// returns `request`.
    Activate {
        request: u32,
        id: String,
        minimize: Vec<String>,
    },
}

pub(super) fn commands_json(commands: &[Command]) -> String {
    serde_json::to_string(commands).expect("commands serialize to JSON")
}

/// Everything the script should show. Sent whole on every change.
#[derive(Debug, Serialize)]
pub(super) struct Scene {
    pub seq: u64,
    /// Preview update cap; 0 means every source frame.
    pub fps: u32,
    pub previews: Vec<PreviewScene>,
}

impl Scene {
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("scene serializes to JSON")
    }
}

/// One preview, flattened so the script can store it as a `ListModel` row. Position and
/// size are KWin's logical pixels; borders and labels are Xwayland pixels, which the
/// script scales by `content_scale`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PreviewScene {
    /// Source window, as KWin's `{uuid}`.
    pub id: String,
    /// Changes when the preview comes to stand for another source or scale. Clicks and
    /// drops return it, so one that began before the change can be told apart.
    pub revision: u32,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    /// Logical pixels per Xwayland pixel, applied to everything inside the preview.
    pub content_scale: f64,
    pub visible: bool,
    /// 0.0–1.0, applied to the whole preview.
    pub opacity: f64,
    /// Live thumbnail; otherwise `fill` is shown.
    pub live: bool,
    /// Static fill color as `#AARRGGBB`; empty for live previews.
    pub fill: String,
    /// 0 draws no border.
    pub border_width: u16,
    pub border_color: String,
    /// Empty draws no label.
    pub label: String,
    pub label_color: String,
    /// Font family.
    pub label_font: String,
    /// Style name within the family, such as `Bold`; empty for the default.
    pub label_font_style: String,
    pub label_size: u16,
    pub label_x: i32,
    pub label_y: i32,
    /// The source is skipped while cycling; the preview is crossed out.
    pub skipped: bool,
    /// The source is minimized; the preview shows the minimized overlay.
    pub minimized: bool,
    pub minimized_overlay: bool,
    /// Hold an extra hidden thumbnail so a native client keeps rendering between ticks.
    pub keep_alive: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOW: &str = r#"{"id":"{a}","caption":"EVE - Pilot","class":"exefile.exe","pid":42,"minimized":false,"x":10,"y":20,"kind":"x11"}"#;

    #[test]
    fn hello_parses_window_list() {
        let hello: Hello = serde_json::from_str(&format!(
            r#"{{"protocol":6,"generation":2,"windows":[{WINDOW}],"active":"{{a}}","scale":1.5}}"#
        ))
        .unwrap();
        assert_eq!(hello.protocol, 6);
        assert_eq!(hello.generation, 2);
        assert_eq!(hello.scale, 1.5);
        assert_eq!(hello.windows.len(), 1);
        assert_eq!(hello.windows[0].caption, "EVE - Pilot");
        assert_eq!(hello.windows[0].kind, WindowKind::X11);
        assert_eq!(hello.active.as_deref(), Some("{a}"));
    }

    #[test]
    fn unknown_window_kind_is_other() {
        let window: WindowInfo =
            serde_json::from_str(&WINDOW.replace(r#""x11""#, r#""internal""#)).unwrap();
        assert_eq!(window.kind, WindowKind::Other);
    }

    #[test]
    fn events_parse_by_type_tag() {
        let added: ScriptEvent =
            serde_json::from_str(&format!(r#"{{"type":"windowAdded","window":{WINDOW}}}"#))
                .unwrap();
        assert!(matches!(added, ScriptEvent::WindowAdded { window } if window.id == "{a}"));

        let changed: ScriptEvent =
            serde_json::from_str(&format!(r#"{{"type":"windowChanged","window":{WINDOW}}}"#))
                .unwrap();
        assert!(matches!(changed, ScriptEvent::WindowChanged { .. }));

        let removed: ScriptEvent =
            serde_json::from_str(r#"{"type":"windowRemoved","id":"{a}"}"#).unwrap();
        assert!(matches!(removed, ScriptEvent::WindowRemoved { id } if id == "{a}"));

        let activated: ScriptEvent =
            serde_json::from_str(r#"{"type":"activated","id":null}"#).unwrap();
        assert!(matches!(activated, ScriptEvent::Activated { id: None }));

        let applied: ScriptEvent =
            serde_json::from_str(r#"{"type":"sceneApplied","seq":7}"#).unwrap();
        assert!(matches!(applied, ScriptEvent::SceneApplied { seq: 7 }));
    }

    #[test]
    fn input_events_parse() {
        let click: ScriptEvent =
            serde_json::from_str(r#"{"type":"click","id":"{a}","revision":4,"button":"left"}"#)
                .unwrap();
        assert!(matches!(
            click,
            ScriptEvent::Click {
                revision: 4,
                button: MouseButton::Left,
                ..
            }
        ));
        let drag: ScriptEvent =
            serde_json::from_str(r#"{"type":"dragEnd","id":"{a}","revision":4,"x":12,"y":-4}"#)
                .unwrap();
        assert!(
            matches!(drag, ScriptEvent::DragEnd { revision: 4, x, y, .. } if x == 12.0 && y == -4.0)
        );
        let done: ScriptEvent =
            serde_json::from_str(r#"{"type":"activateDone","request":3}"#).unwrap();
        assert!(matches!(done, ScriptEvent::ActivateDone { request: 3 }));
    }

    #[test]
    fn commands_serialize_with_type_tags() {
        let json = commands_json(&[Command::Activate {
            request: 3,
            id: "{a}".into(),
            minimize: vec!["{b}".into()],
        }]);
        assert_eq!(
            json,
            r#"[{"type":"activate","request":3,"id":"{a}","minimize":["{b}"]}]"#
        );
    }

    #[test]
    fn events_carry_their_generation() {
        let message: EventMessage =
            serde_json::from_str(r#"{"type":"sceneApplied","seq":7,"generation":2}"#).unwrap();
        assert_eq!(message.generation, 2);
        assert!(matches!(
            message.event,
            ScriptEvent::SceneApplied { seq: 7 }
        ));
        assert!(
            serde_json::from_str::<EventMessage>(r#"{"type":"sceneApplied","seq":7}"#).is_err()
        );
    }

    #[test]
    fn unknown_event_type_is_an_error() {
        assert!(serde_json::from_str::<ScriptEvent>(r#"{"type":"later"}"#).is_err());
    }

    #[test]
    fn empty_scene_serializes() {
        let scene = Scene {
            seq: 3,
            fps: 30,
            previews: Vec::new(),
        };
        assert_eq!(scene.to_json(), r#"{"seq":3,"fps":30,"previews":[]}"#);
    }
}
