# KWin previews (experimental)

On a KDE Plasma 6 Wayland session, KWin can draw the previews itself instead of EVE Preview Manager drawing them through XWayland. This is an experiment: it is off by default, and the usual X11 previews stay the supported choice.

It was built and tested against **KWin 6.8.4**. Other versions may work. The Flatpak has not been tested with it.

## Turning it on

Quit EVE Preview Manager, then start it with this environment variable:

```bash
EPM_PREVIEW_BACKEND=kwin eve-preview-manager
```

Your profiles, saved positions, and hotkeys stay the same. Start it without the variable to go back to the X11 previews.

If KWin previews cannot start within 8 seconds, EVE Preview Manager uses the X11 previews and the manager shows why. Messages from the KWin side are in the journal:

```bash
journalctl --user -b -g eve-preview-manager
```

## Differences from the X11 previews

- **No group drag.** Holding both mouse buttons does nothing. Drag previews one at a time with the right mouse button.
- **Snapping happens on release.** A preview follows the pointer freely and snaps when you drop it.
- **No skipping by click.** Use the Toggle Skip hotkey. Holding Ctrl or Alt while clicking a preview changes nothing.
- **Login screens lose their character on Save & Apply.** Skipped characters stay skipped, but a logged-out client is no longer tied to its last character until it logs in again.

## What still needs X11

Only the previews move to KWin. The manager window and both hotkey backends still use X11, so XWayland has to be running. If KWin crashes, XWayland goes with it and the manager closes; start it again afterwards.

## For developers

`EPM_KWIN_PREVIEW_FPS` caps how often previews update. Use it for measurements only, because a cap leaks memory in KWin. The details are in `src/daemon/kwin/mod.rs`.

The unit tests cover the daemon's side. Nothing tests the QML script or the compositor automatically, so check these by hand after changing either one. Use a session of its own, not your desktop. This starts one without a screen, with a separate session bus and settings:

```bash
(
  export XDG_RUNTIME_DIR=$(mktemp -d) XDG_CONFIG_HOME=$(mktemp -d)
  export XDG_SESSION_TYPE=wayland EPM_PREVIEW_BACKEND=kwin
  dbus-run-session -- kwin_wayland --virtual --xwayland --no-lockscreen \
    "env LD_LIBRARY_PATH=$LD_LIBRARY_PATH ./target/debug/eve-preview-manager"
)
```

(NixOS starts KWin without `LD_LIBRARY_PATH`, which the development shell needs, so the command passes it on.)

| Check | Expected result |
| --- | --- |
| Stop KWin with `kill -STOP`, start the daemon, then resume KWin after the fallback. | X11 previews take over within 8 seconds. No script named `eve-preview-manager-<pid>-<n>` is left (`isScriptLoaded` on `/Scripting`). |
| Shut the daemon down while it waits for a stopped KWin. | It exits at once with status 0 and does not try X11. |
| Kill the session bus while previews are shown. | The daemon exits with an error status, and the manager reports a crash. |
| Set the opacity to 75% and put a white window behind a preview. | The live image and the black margin are equally see-through. |
| Repeat that at 150% display scale. | The image, label, and border are as sharp as at 100% opacity. |
| Change only the class of a window so that it matches a custom source (`xprop -f WM_CLASS 8s -set WM_CLASS <class>`). | Its preview appears. |
| Choose a bold or oblique font. | The label uses that style. |
| Press both mouse buttons on a preview, in either order, and release them in either order. | No client switch and no move. |
| Start dragging a preview, and switch its client to another character before releasing. | The preview returns to the new character's position, and nothing is saved. |

Virtual KWin cannot show everything. Before a release, also try it with real EVE clients: switching, dragging, cycling, a character swap, and previews over a fullscreen client.
