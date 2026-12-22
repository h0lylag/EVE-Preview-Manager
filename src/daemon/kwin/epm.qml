// EVE Preview Manager: KWin preview script.
//
// EPM generates this file, loads it into KWin over D-Bus at run time, and unloads it on
// exit. EPM makes every decision; this script only reports windows, draws the scenes EPM
// sends, and reports back. The @NAME@ placeholders are filled in by EPM.
import QtQuick
import QtQuick.Window
import org.kde.kwin as KWinComponents
import org.kde.plasma.workspace.dbus as DBus

Item {
    id: root

    readonly property string epmService: @EPM_SERVICE@
    readonly property string epmPath: @EPM_PATH@
    readonly property string epmInterface: @EPM_INTERFACE@
    readonly property string scriptName: @SCRIPT_NAME@
    readonly property string previewTitle: @PREVIEW_TITLE@
    readonly property int protocol: @PROTOCOL@
    // Which load of the script this is; EPM ignores calls from earlier ones.
    readonly property int generation: @GENERATION@
    readonly property string nullId: "{00000000-0000-0000-0000-000000000000}"

    // Sequence number of the last applied scene; -1 before the first one.
    property real seq: -1
    property bool stopping: false
    // Preview update cap from the scene; 0 means every source frame. A cap leaks memory in
    // KWin (see FPS_ENV in mod.rs), so it is only for experiments.
    property int fps: 0

    // The highest output scale, which KWin also uses for Xwayland.
    readonly property real outputScale: {
        const screens = KWinComponents.Workspace.screens;
        let scale = 0;
        for (let i = 0; i < screens.length; i++)
            scale = Math.max(scale, screens[i].devicePixelRatio);
        return scale || 1;
    }
    onOutputScaleChanged: {
        if (seq >= 0) // Before the first scene, Hello reports it.
            sendEvent({ type: "scaleChanged", scale: outputScale });
    }

    // KWin windows by id, for damage tracking and commands. Not reactive by itself, so
    // windowsRevision changes whenever the map does.
    property var windowsById: ({})
    property int windowsRevision: 0
    // The WindowWatcher of each window in windowsById.
    property var watchersById: ({})

    function log(message) {
        console.info("eve-preview-manager:", message);
    }

    // KWin exposes no X11 flag to scripts; the object's class name tells them apart.
    function windowKind(w) {
        const name = String(w);
        if (name.indexOf("X11Window") >= 0)
            return "x11";
        if (name.indexOf("XdgToplevelWindow") >= 0 || name.indexOf("WaylandWindow") >= 0)
            return "wayland";
        return "other";
    }

    function isCandidate(w) {
        return w.normalWindow && w.captionNormal !== root.previewTitle;
    }

    function windowInfo(w) {
        return {
            id: String(w.internalId),
            // The title as the client set it, without KWin's suffixes.
            caption: w.captionNormal,
            class: w.resourceClass,
            pid: w.pid,
            minimized: w.minimized,
            x: w.x,
            y: w.y,
            kind: windowKind(w)
        };
    }

    function track(w) {
        const id = String(w.internalId);
        windowsById[id] = w;
        windowsRevision++;
        watchersById[id] = windowWatcher.createObject(root, { target: w });
    }

    function untrack(w) {
        const id = String(w.internalId);
        watchersById[id].destroy();
        delete watchersById[id];
        delete windowsById[id];
        windowsRevision++;
    }

    function hello() {
        const windows = [];
        const list = KWinComponents.Workspace.windows;
        for (let i = 0; i < list.length; i++) {
            const w = list[i];
            if (!isCandidate(w))
                continue;
            if (!(String(w.internalId) in windowsById))
                track(w);
            windows.push(windowInfo(w));
        }
        const active = KWinComponents.Workspace.activeWindow;
        helloCall.arguments = [JSON.stringify({
            protocol: root.protocol,
            generation: root.generation,
            windows: windows,
            active: active ? String(active.internalId) : null,
            scale: outputScale
        })];
        helloCall.call();
    }

    function sendEvent(event) {
        if (stopping)
            return;
        event.generation = generation;
        eventCall.arguments = [JSON.stringify(event)];
        eventCall.call();
    }

    function previewRow(p) {
        return {
            wid: p.id,
            revision: p.revision,
            px: p.x,
            py: p.y,
            pw: p.width,
            ph: p.height,
            contentScale: p.contentScale,
            shown: p.visible,
            alpha: p.opacity,
            live: p.live,
            fill: p.fill || "#ff000000",
            borderWidth: p.borderWidth,
            borderColor: p.borderColor,
            label: p.label,
            labelColor: p.labelColor,
            labelFont: p.labelFont,
            labelFontStyle: p.labelFontStyle,
            labelSize: Math.max(1, p.labelSize),
            labelX: p.labelX,
            labelY: p.labelY,
            skipped: p.skipped,
            minimized: p.minimized,
            minimizedOverlay: p.minimizedOverlay,
            keepAlive: p.keepAlive
        };
    }

    // Update rows in place, so existing preview windows (and their thumbnails) persist.
    function syncPreviews(previews) {
        const wanted = {};
        for (let i = 0; i < previews.length; i++)
            wanted[previews[i].id] = previews[i];
        for (let i = previewModel.count - 1; i >= 0; i--) {
            if (!(previewModel.get(i).wid in wanted))
                previewModel.remove(i);
        }
        const rows = {};
        for (let i = 0; i < previewModel.count; i++)
            rows[previewModel.get(i).wid] = i;
        for (let i = 0; i < previews.length; i++) {
            const row = previewRow(previews[i]);
            if (row.wid in rows)
                previewModel.set(rows[row.wid], row);
            else
                previewModel.append(row);
        }
    }

    function applyScene(json) {
        if (stopping)
            return;
        let scene;
        try {
            scene = JSON.parse(json);
        } catch (error) {
            log("unreadable scene: " + error);
            return;
        }
        if (scene.seq <= seq)
            return; // An older scene arriving late.
        const gap = seq >= 0 && scene.seq > seq + 1;
        seq = scene.seq;
        fps = scene.fps;
        syncPreviews(scene.previews);
        sendEvent({ type: "sceneApplied", seq: scene.seq });
        if (gap) {
            log("missed a scene; asking EPM for the current one");
            hello();
        }
    }

    function applyCommands(json) {
        if (stopping)
            return;
        let commands;
        try {
            commands = JSON.parse(json);
        } catch (error) {
            log("unreadable commands: " + error);
            return;
        }
        for (let i = 0; i < commands.length; i++) {
            const command = commands[i];
            if (command.type === "activate") {
                activate(command.id, command.minimize);
                sendEvent({ type: "activateDone", request: command.request });
            } else {
                log("unknown command: " + command.type);
            }
        }
    }

    // Activation is synchronous in KWin 6.8 (Workspace::requestFocus sets the active
    // window at once, X11 clients included) and unminimizes the window. The other
    // clients are minimized only once the switch has happened, so a refused activation
    // never leaves the user without a client.
    function activate(id, minimize) {
        const w = windowsById[id];
        if (!w) {
            log("activate: unknown window " + id);
            return;
        }
        KWinComponents.Workspace.activeWindow = w;
        if (KWinComponents.Workspace.activeWindow !== w) {
            log("activate: KWin refused to activate " + id);
            return;
        }
        for (let i = 0; i < minimize.length; i++) {
            const other = windowsById[minimize[i]];
            if (other && other !== w)
                other.minimized = true;
        }
    }

    function stop(reason) {
        if (stopping)
            return;
        stopping = true;
        log("stopping: " + reason);
        previewModel.clear();
        unloadCall.arguments = [root.scriptName];
        unloadCall.call();
    }

    // Reports title, class and minimize changes of one window. The connections belong to the
    // script, so they go when it is unloaded; handlers connected in JavaScript would outlive
    // it.
    Component {
        id: windowWatcher

        Connections {
            function onCaptionNormalChanged() {
                root.sendEvent({ type: "windowChanged", window: root.windowInfo(target) });
            }
            function onWindowClassChanged() {
                root.sendEvent({ type: "windowChanged", window: root.windowInfo(target) });
            }
            function onMinimizedChanged() {
                root.sendEvent({ type: "windowChanged", window: root.windowInfo(target) });
            }
        }
    }

    ListModel {
        id: previewModel
    }

    // One frameless, unmanaged KWin-internal window per preview. The window's own opacity
    // stays at 1: KWin ignores translucent windows when it scans out a fullscreen client
    // directly, which would hide the previews over it.
    Instantiator {
        model: previewModel

        delegate: Window {
            id: win

            readonly property string wid: model.wid
            readonly property var source: {
                root.windowsRevision;
                return root.windowsById[wid] || null;
            }
            readonly property bool capped: root.fps > 0
            // Whether the thumbnail currently holds a KWin source (renders on damage).
            property bool live: !capped
            // Set by source damage; a capped tick only refreshes a changed window.
            property bool dirty: true

            // Right-button drag: the window follows the pointer, then stays at the drop
            // point until EPM's next scene places it (snapped), or until `settle` expires
            // when EPM keeps it where it is.
            property bool dragging: false
            property bool settling: false
            property real dragX: 0
            property real dragY: 0
            // The pointer's offset inside the window when the drag began.
            property real grabX: 0
            property real grabY: 0
            readonly property int sceneX: model.px
            readonly property int sceneY: model.py

            // The preview's revision at the press, sent back with the gesture's result.
            readonly property int revision: model.revision
            property int pressRevision: 0
            // This gesture must do nothing: another button joined in, or the preview now
            // stands for something else. Only the first press of the next one clears it.
            property bool cancelled: false

            function cancelGesture() {
                cancelled = true;
                dragging = false;
                settling = false;
            }

            flags: Qt.FramelessWindowHint | Qt.WindowDoesNotAcceptFocus | Qt.BypassWindowManagerHint
            transientParent: null
            title: root.previewTitle
            color: "transparent"
            x: dragging || settling ? dragX : sceneX
            y: dragging || settling ? dragY : sceneY
            width: model.pw
            height: model.ph
            visible: model.shown

            onCappedChanged: live = !capped
            onSceneXChanged: settling = false
            onSceneYChanged: settling = false
            onRevisionChanged: cancelGesture()
            // A window hidden mid-drag gets no release: end the drag at the scene's position.
            onVisibleChanged: {
                if (!visible) {
                    dragging = false;
                    settling = false;
                }
            }
            // The refreshed frame is on screen: drop the source until the next tick.
            onFrameSwapped: {
                if (capped && live)
                    live = false;
            }

            Connections {
                target: win.capped ? win.source : null
                function onDamaged() {
                    win.dirty = true;
                }
                function onFrameGeometryChanged() {
                    win.dirty = true;
                }
            }

            Timer {
                interval: Math.max(1, Math.round(1000 / Math.max(root.fps, 1)))
                running: win.capped && win.visible && model.live
                repeat: true
                onTriggered: {
                    if (!win.dirty)
                        return;
                    win.dirty = false;
                    win.live = true;
                    hold.restart();
                }
            }

            // If no frame is swapped (nothing changed), drop the source anyway.
            Timer {
                id: hold
                interval: 50
                onTriggered: win.live = !win.capped
            }

            Timer {
                id: settle
                interval: 500
                onTriggered: win.settling = false
            }

            // Left click activates the source; right drag moves the preview. Global
            // pointer positions come from KWin, so the window's own moves do not feed back.
            MouseArea {
                anchors.fill: parent
                z: 1
                acceptedButtons: Qt.LeftButton | Qt.RightButton
                preventStealing: true

                onPressed: function (mouse) {
                    if (mouse.buttons & ~mouse.button) {
                        win.cancelGesture();
                        return;
                    }
                    win.cancelled = false;
                    win.pressRevision = win.revision;
                    if (mouse.button !== Qt.RightButton)
                        return;
                    const cursor = KWinComponents.Workspace.cursorPos;
                    win.dragX = win.x;
                    win.dragY = win.y;
                    win.grabX = cursor.x - win.x;
                    win.grabY = cursor.y - win.y;
                    win.settling = false;
                    win.dragging = true;
                }
                onPositionChanged: function (mouse) {
                    if (!win.dragging)
                        return;
                    const cursor = KWinComponents.Workspace.cursorPos;
                    win.dragX = cursor.x - win.grabX;
                    win.dragY = cursor.y - win.grabY;
                }
                onReleased: function (mouse) {
                    if (mouse.button !== Qt.RightButton || !win.dragging)
                        return;
                    win.dragging = false;
                    if (win.dragX === win.sceneX && win.dragY === win.sceneY)
                        return; // Not moved.
                    win.settling = true;
                    settle.restart();
                    root.sendEvent({
                        type: "dragEnd",
                        id: win.wid,
                        revision: win.pressRevision,
                        x: win.dragX,
                        y: win.dragY
                    });
                }
                // A grab taken away mid-drag: return to the scene's position.
                onCanceled: win.dragging = false
                onClicked: function (mouse) {
                    if (mouse.button !== Qt.LeftButton || win.cancelled)
                        return;
                    root.sendEvent({
                        type: "click",
                        id: win.wid,
                        revision: win.pressRevision,
                        button: "left"
                    });
                }
            }

            // Opacity for the preview as a whole. Without the layer each item would blend on its
            // own, and the black behind the thumbnail would show through it. The layer sits
            // outside the scaled content, so its texture has the window's size.
            Item {
                anchors.fill: parent
                opacity: model.alpha
                layer.enabled: model.alpha < 1

                // Laid out in Xwayland pixels, like the profile's border and label sizes.
                Item {
                    width: win.width / model.contentScale
                    height: win.height / model.contentScale
                    scale: model.contentScale
                    transformOrigin: Item.TopLeft

                    Rectangle {
                        anchors.fill: parent
                        color: model.live ? "black" : model.fill
                    }

                    KWinComponents.WindowThumbnail {
                        anchors.fill: parent
                        visible: model.live
                        wId: model.live && win.live ? win.wid : root.nullId
                    }

                    Rectangle {
                        anchors.fill: parent
                        visible: model.minimizedOverlay
                        color: "#80000000"

                        Text {
                            anchors.centerIn: parent
                            text: "MINIMIZED"
                            color: "white"
                            font.pixelSize: 14
                        }
                    }

                    // Skipped while cycling: a red cross under the label, as on X11.
                    Item {
                        anchors.fill: parent
                        visible: model.skipped
                        clip: true

                        Repeater {
                            model: [1, -1]

                            Rectangle {
                                required property int modelData

                                anchors.centerIn: parent
                                width: Math.hypot(parent.width, parent.height)
                                height: 3
                                rotation: modelData * Math.atan2(parent.height, parent.width) * 180 / Math.PI
                                color: "red"
                                antialiasing: true
                            }
                        }
                    }

                    Text {
                        x: model.labelX
                        y: model.labelY
                        visible: text !== ""
                        text: model.label
                        // Labels come from window titles, which must never load as rich text.
                        textFormat: Text.PlainText
                        color: model.labelColor
                        font.family: model.labelFont
                        font.styleName: model.labelFontStyle
                        font.pixelSize: model.labelSize
                    }

                    Rectangle {
                        anchors.fill: parent
                        visible: model.borderWidth > 0
                        color: "transparent"
                        border.width: model.borderWidth
                        border.color: model.borderColor
                    }
                }
            }
        }
    }

    // Keep-alive: a never-shown window holding a second thumbnail of each native client.
    // Its source keeps the client receiving frame callbacks between capped ticks while it
    // is hidden or minimized; it renders once and then waits (KWin 6.8).
    Window {
        visible: false
        width: 1
        height: 1
        flags: Qt.FramelessWindowHint | Qt.BypassWindowManagerHint
        transientParent: null
        title: root.previewTitle

        Repeater {
            model: previewModel

            KWinComponents.WindowThumbnail {
                width: 1
                height: 1
                wId: root.fps > 0 && model.keepAlive ? model.wid : root.nullId
            }
        }
    }

    KWinComponents.DBusCall {
        id: helloCall
        service: root.epmService
        path: root.epmPath
        dbusInterface: root.epmInterface
        method: "Hello"
        onFinished: function (reply) {
            root.applyScene(reply[0]);
        }
        onFailed: root.stop("Hello failed")
    }

    KWinComponents.DBusCall {
        id: eventCall
        service: root.epmService
        path: root.epmPath
        dbusInterface: root.epmInterface
        method: "Event"
        onFailed: root.log("an Event call failed")
    }

    KWinComponents.DBusCall {
        id: unloadCall
        service: "org.kde.KWin"
        path: "/Scripting"
        dbusInterface: "org.kde.kwin.Scripting"
        method: "unloadScript"
    }

    // EPM pushes scenes and commands as D-Bus signals, the only way into a running KWin
    // script.
    DBus.SignalWatcher {
        service: root.epmService
        path: root.epmPath
        iface: root.epmInterface

        function dbusScene(json) {
            root.applyScene(json);
        }

        function dbusCommands(json) {
            root.applyCommands(json);
        }
    }

    // When EPM leaves the bus (exit or crash), clean up instead of leaving stale previews.
    DBus.DBusServiceWatcher {
        watchedService: root.epmService
        onRegisteredChanged: {
            if (!registered)
                root.stop("EPM left the session bus");
        }
    }

    Connections {
        target: KWinComponents.Workspace

        function onWindowAdded(w) {
            if (!root.isCandidate(w))
                return;
            root.track(w);
            root.sendEvent({ type: "windowAdded", window: root.windowInfo(w) });
        }

        function onWindowRemoved(w) {
            const id = String(w.internalId);
            if (!(id in root.windowsById))
                return;
            root.untrack(w);
            root.sendEvent({ type: "windowRemoved", id: id });
        }

        function onWindowActivated(w) {
            root.sendEvent({ type: "activated", id: w ? String(w.internalId) : null });
        }
    }

    Component.onCompleted: {
        log("started");
        hello();
    }
}
