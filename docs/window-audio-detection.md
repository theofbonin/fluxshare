# Window audio on GNOME Wayland: which app owns the shared window?

Problem: when a window is shared, FluxShare must pick the audio of the app that owns it. The
ScreenCast portal hands us a PipeWire node, not a PID. Before this change we guessed ("only one
app playing → that app, else all apps except us") or let the user pick from a list of bare
process names ("pw-play", "Brave").

Tested on the test machine (Debian 13): gnome-shell 48.7, mutter 48.7, xdg-desktop-portal 1.20.3,
xdg-desktop-portal-gnome 48.0, PipeWire 1.4.2, WirePlumber 0.5.8. FluxShare is not sandboxed.

## Summary

| Signal | Tells us the window? | Usable by a regular app? |
|---|---|---|
| Portal `Start` stream props (`id`, `source_type`, `position`, `size`, `mapping_id`) | no | yes |
| Mutter screencast PipeWire node props | no (`media.name=meta-screen-cast-src`, `node.name=gnome-shell`) | yes |
| **Portal restore data in the permission store** | **yes: desktop app id + window title** | **yes (host apps, persistent shares)** |
| `org.gnome.Shell.Introspect.GetWindows` | yes (id, app-id, title, wm-class, size) | no: allowlist / unsafe mode |
| `org.gnome.Shell.Eval` (what Fluxer's desktop app tries) | yes | no: unsafe mode only (GNOME 41+) |
| `org.gnome.Mutter.ScreenCast.RecordWindow` (bypass portal) | needs a window id (else records the *focused* window) | yes, but no picker and no way to get ids |
| MPRIS (`org.mpris.MediaPlayer2.*`) | no, but gives "what it plays" per player PID | yes |
| PipeWire stream `media.title` / `media.name` | no, but sometimes the track/tab | yes |
| `/proc/<pid>/cgroup` systemd scope `app-[gnome-]<desktop-id>-N.scope` | maps a PID to the desktop app that launched it | yes |

**Recommendation (implemented):** after the portal pick, read the window's (app id, title) from
the permission store with our restore token; match the desktop app id to audio PIDs via the
systemd scope, the process tree's executables and the `.desktop` entry; use those PIDs. Fall back
to the old guess when the lookup or the match fails. When no running process matches the app id
at all (unknown app, games, Wine), the window title is compared with each playing app's name,
launcher, MPRIS/media title and executable name (`title_match_pids`: share of the candidate's
words found in the title, at least 60%, a single clear winner) before falling back. Label picker rows with launcher app + MPRIS
title / PipeWire media title, and the matched app with the window title.

## Details

### (a) Which window did the user pick?

**Portal response.** `Start` returns per stream: `id`, `position`, `size`, `source_type`,
`mapping_id` (ScreenCast v5+). xdg-desktop-portal-gnome only uses `mapping_id` for monitors
(RemoteDesktop input mapping). Nothing identifies a window's app.
<https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.ScreenCast.html>

**PipeWire node.** `pw-dump` of the active mutter stream (node 221 during a live FluxShare share):
only `media.class=Stream/Output/Video`, `media.name=meta-screen-cast-src`, `node.name=gnome-shell`,
`client.id` (gnome-shell). No window id, title or PID.

**Restore data (the working signal).** With `persist_mode` = 2 (we already use
`ExplicitlyRevoked`), xdg-desktop-portal stores the backend's restore data in the permission
store, table `screencast`, **id = the restore token returned to us**
(`xdp_session_persistence_set_persistent_permissions`,
<https://github.com/flatpak/xdg-desktop-portal/blob/1.20.3/src/xdp-session-persistence.c>).
xdg-desktop-portal-gnome serializes each window stream as `(u id, u 2, v (s app_id, s title))`
inside `('GNOME', u 1, v (x created, x last_used, a(uuv) streams))`
(`serialize_screen_cast_streams_as_restore_data`,
<https://gitlab.gnome.org/GNOME/xdg-desktop-portal-gnome/-/blob/48.0/src/screencast.c>).
`org.freedesktop.impl.portal.PermissionStore.Lookup("screencast", token)` works for any host
app on the session bus. Real entries on the test machine:

    ('com.t3tools.T3Code.desktop', 'No project / Rust Fluxer Screen Share Feasibility')
    ('example-launcher.desktop', 'Example Launcher')

`app_id` is gnome-shell's `ShellApp` id (the `.desktop` file), may be empty for unknown apps.
Caveats: GNOME backend only (KDE stores different data); needs a persistent share; a Flatpak
build would need `--talk-name=org.freedesktop.impl.portal.PermissionStore` (not granted today,
and inside the sandbox `/proc` of host processes isn't visible either). Each window pick makes
a new token that FluxShare never reuses, so entries accumulate in the store (pre-existing;
could be deleted with `PermissionStore.Delete` after reading).

**Introspect.** `GetWindows` / `GetRunningApplications` return `AccessDenied: ... is not
allowed` here. gnome-shell's `misc/introspect.js` only allows callers owning
`org.freedesktop.impl.portal.desktop.gtk` or `.gnome` (both owned by the running portal
backends) or when `global.context.unsafe_mode` is on (Looking Glass, `--unsafe-mode`)
(<https://gitlab.gnome.org/GNOME/gnome-shell/-/blob/48.7/js/misc/introspect.js>, checked in the
installed `libshell-16.so` resources). Not usable.

**Mutter's ScreenCast API directly.** `org.gnome.Mutter.ScreenCast.CreateSession` succeeds for
a normal app (tested); the only check is that later calls come from the same peer
(`check_permission` in `meta-screen-cast-session.c`). `RecordWindow` takes `window-id` (t) and
without it records the focused window
(<https://gitlab.gnome.org/GNOME/mutter/-/blob/48.7/data/dbus-interfaces/org.gnome.Mutter.ScreenCast.xml>).
Window ids only come from Introspect, so this offers no picker and no identity; GNOME also shows
the sharing indicator. Not useful for us.

**Title heuristics.** Matching a window title against MPRIS titles or browser tab names would
only work without the restore data if we had the window title, which we don't. With the restore
data we have the app id, which is a better key than the title.

**Others.** GNOME 47–49 added no portal property exposing the source window. Fluxer's desktop
app (`fluxer_desktop/src/main/LinuxAudioCapture.ts`, `native/linux-portals`) resolves the window
PID via X11 `_NET_WM_PID`, KWin's D-Bus window objects or `org.gnome.Shell.Eval` (blocked on
GNOME Wayland), else asks the user; its picker labels nodes by `application.name` /
`application.process.binary` / `media.name`. Vesktop's venmic
(<https://github.com/Vencord/venmic>) lists PipeWire nodes and lets the user pick (by
`application.name`, `node.name`, `media.name`); Discord's Linux client does not do window audio
on Wayland. OBS's PipeWire capture can't tie a window to audio on Wayland; the third-party
"Application Audio Capture" plugin (<https://github.com/dimtpap/obs-pipewire-audio-capture>)
matches by `application.name` / `application.process.binary` chosen by the user.

### (b) Meaningful picker rows

- **PipeWire stream props.** Brave: `application.name=Brave`, `application.icon-name=brave-browser`,
  `media.name=Playback` (Chromium never puts the tab title there). pw-play: `media.name` = file
  name or `-`; with `-P '{ media.title = "…" }'` it's set. mpv and some players set a useful
  `media.title`/`media.name`. So: use `media.title`, else `media.name` unless generic
  (`Playback`, `-`, `AudioStream`, …) or equal to the app name.
- **MPRIS.** Players and browsers expose `org.mpris.MediaPlayer2.<name>` with `PlaybackStatus`
  and `Metadata` (`xesam:title`, `xesam:artist`)
  (<https://specifications.freedesktop.org/mpris-spec/latest/>). Brave's bus name is
  `org.mpris.MediaPlayer2.brave.instance557253`; its owner PID (557253, via
  `GetConnectionUnixProcessID`) is the browser's main process while audio comes from its audio
  service child (557548), so we match players to an audio PID or any of its parents. Only
  Playing/Paused players with a title are used.
- **Launcher app.** `/proc/<pid>/cgroup` → `app-gnome-example\x2dlauncher-3312.scope` → desktop id
  `example-launcher` → `Name=Example Launcher`. This turns 18 identical "pw-play" rows into
  "pw-play (Example Launcher)". Brave puts itself in `app-org.chromium.Chromium-<pid>.scope` (no such
  .desktop, so nothing is shown).
- **Icons.** `application.icon-name` is available for some apps (Brave), and the `.desktop`
  `Icon=` for launched apps, but showing them needs icon-theme lookup and SVG/PNG loading in
  the UI. Not done (data is kept in `AudioApp::icon_name`).

### Matching a desktop app id to audio PIDs

Keys from the window: desktop id stem, `StartupWMClass`, the `Exec` binary name (raw and after
resolving symlinks) and the resolved binary's directory when it isn't a shared bin dir (e.g.
`/opt/brave.com/brave-origin`). An audio PID matches when its systemd scope's desktop id is one
of the keys, or it or a parent (up to 8 levels, stopping at systemd/gnome-shell) has a matching
`exe` name, `comm` or `exe` directory. Tested: the "Example Launcher" window matched all of Example Launcher's
`pw-play` children and nothing else. Brave (`com.brave.Origin.desktop` → `/opt/brave.com/
brave-origin/brave-origin`; audio process exe `/opt/brave.com/brave-origin/brave`) matches by
directory.

Known limits: a process launched from another app (e.g. a player started in VS Code's terminal)
inherits that app's scope and would match a VS Code window; apps without a `.desktop` file only
match by executable name.
