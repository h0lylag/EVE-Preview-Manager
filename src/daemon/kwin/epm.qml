// EVE Preview Manager: KWin preview script.
//
// EPM generates this file, loads it into KWin over D-Bus at run time, and unloads it on
// exit. EPM makes every decision; this script only reports windows, applies the scenes EPM
// sends, and reports back. The @NAME@ placeholders are filled in by EPM.
import QtQuick
import org.kde.kwin as KWinComponents
import org.kde.plasma.workspace.dbus as DBus

Item {
    id: root

    readonly property string epmService: @EPM_SERVICE@
    readonly property string epmPath: @EPM_PATH@
    readonly property string epmInterface: @EPM_INTERFACE@
    readonly property string scriptName: @SCRIPT_NAME@
    readonly property int protocol: @PROTOCOL@

    // Sequence number of the last applied scene; -1 before the first one.
    property real seq: -1
    property bool stopping: false

    function log(message) {
        console.info("eve-preview-manager:", message);
    }

    function windowInfo(w) {
        return { id: String(w.internalId), caption: w.caption };
    }

    function hello() {
        const windows = [];
        const list = KWinComponents.Workspace.windows;
        for (let i = 0; i < list.length; i++) {
            if (list[i].normalWindow)
                windows.push(windowInfo(list[i]));
        }
        helloCall.arguments = [JSON.stringify({ protocol: root.protocol, windows: windows })];
        helloCall.call();
    }

    function sendEvent(event) {
        if (stopping)
            return;
        eventCall.arguments = [JSON.stringify(event)];
        eventCall.call();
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
        sendEvent({ type: "sceneApplied", seq: scene.seq });
        if (gap) {
            log("missed a scene; asking EPM for the current one");
            hello();
        }
    }

    function stop(reason) {
        if (stopping)
            return;
        stopping = true;
        log("stopping: " + reason);
        unloadCall.arguments = [root.scriptName];
        unloadCall.call();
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

    // EPM pushes scenes as a D-Bus signal, the only way into a running KWin script.
    DBus.SignalWatcher {
        service: root.epmService
        path: root.epmPath
        iface: root.epmInterface

        function dbusScene(json) {
            root.applyScene(json);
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
            if (w.normalWindow)
                root.sendEvent({ type: "windowAdded", window: root.windowInfo(w) });
        }

        function onWindowRemoved(w) {
            if (w.normalWindow)
                root.sendEvent({ type: "windowRemoved", id: String(w.internalId) });
        }
    }

    Component.onCompleted: {
        log("started");
        hello();
    }
}
