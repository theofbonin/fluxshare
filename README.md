# FluxShare

A minimal, low-memory native client for [Fluxer](https://fluxer.com) focused on screen sharing:
log in, pick a server and voice channel, share your screen (with all apps' audio) or a window (with one app's audio),
and watch other people's streams. Rust + Slint (software renderer) + LiveKit. ~25 MB RSS idle.

> FluxShare is an unofficial, community-made app. It is not made by, endorsed by or affiliated with Fluxer.

Settings (all saved): stream quality (720p30 by default / 1080p30 / 1080p60), data use (lower / normal /
higher bitrate: sharper picture, needs faster internet), encoder (Auto by default, VP8,
H.264, or H.264 on the GPU: NVIDIA on Linux, any GPU on Windows), manual audio picker, and an optional
preview of your own stream. Auto = VP8 at 720p; at 1080p the GPU encoder when there is one, else VP8. The
status line shows what is really used (e.g. "Auto → VP8"). If H.264/GPU stops producing frames
mid-share, the stream is republished in VP8 within a few seconds (Windows first tries software H.264).
"Hardware video decoding" (off by default) decodes watched streams on the GPU (Linux: NVIDIA
NVDEC; Windows: Media Foundation/DXVA, H.264): less CPU, ~100 MB more RAM while watching, automatic
fallback to software decoding. See `docs/gpu-decoding.md`.

Notification sounds (can be turned off): you or others join/leave the channel, a stream starts/stops,
someone starts/stops watching your stream, the connection drops. Watched streams show a badge when
the picture arrives in low quality (streamer's side) or the connection loses packets.

Language: English or Brazilian Portuguese, following the system language; change it in Settings.

## Getting started

FluxShare is a lightweight app made for one thing: sharing your screen (and watching streams) on
[Fluxer](https://fluxer.com). Everything else, like creating an account or changing a community's
settings, is done in the official Fluxer app or website.

**1. Create a Fluxer account in your browser.** Go to [fluxer.com/register](https://fluxer.com/register)
(or click *Create account* in FluxShare), choose *Register an account*, fill in the form and log in.

![Fluxer start page](docs/tutorial/2-fluxer-welcome.png)
![Fluxer sign-up form](docs/tutorial/3-fluxer-register.png)

**2. Create or join a community.** In FluxShare (after step 3), click the **+** below your servers:
type a name to create one, or paste an invite link to join. Drag a server up or down to reorder the
list. Or do it in Fluxer: click the **+** on the left, then choose *Create community* or *Join community*.

![The + button in Fluxer](docs/tutorial/4-fluxer-plus.png)
![Create or join a community](docs/tutorial/5-fluxer-add-community.png)

**3. Log in to FluxShare with the same account.** Your community is already there (FluxShare calls
it a server), ready to stream: pick a voice channel, then *Share screen* or *Share window*. To watch
someone, click a member marked as live.

![FluxShare login screen](docs/tutorial/6-login.png)
![FluxShare while sharing and watching](docs/ui.png)

The app shows a short version of these steps the first time you open it (*How it works* on the login screen).

![FluxShare's "How it works" guide](docs/tutorial/1-guide.png)

## Install

Download from [Releases](https://github.com/theofbonin/fluxshare/releases):

| System | File | Install |
|---|---|---|
| Windows 10/11 | `fluxshare-*-windows-x64.exe` | Just run it (unsigned: *More info → Run anyway*) |
| Any Linux (Flatpak, auto-updates) | — | `flatpak install --user https://theofbonin.github.io/fluxshare/io.github.theofbonin.FluxShare.flatpakref` (runtime from Flathub; updates via `flatpak update` / GNOME Software) |
| Any Linux (offline Flatpak) | `fluxshare-*-x86_64.flatpak` | `flatpak install --user fluxshare-*.flatpak` (also updates from the repo above) |
| Debian 13 / Ubuntu 24.04+ | `fluxshare-*-amd64.deb` | `sudo apt install ./fluxshare-*.deb` |
| Other Linux | `fluxshare-*-linux-x64.tar.gz` | Unpack, run `./fluxshare` (needs glibc ≥ 2.39, PipeWire) |
| macOS (preview, Apple Silicon) | `fluxshare-*-macos-arm64.tar.gz` | Unpack and open `FluxShare.app` (see [macOS](#macos-preview)) |

Each release has a `SHA256SUMS` file to check downloads.

### Updates

FluxShare checks GitHub releases (pre-releases included) shortly after start and every hour. When a
newer one exists, an *Update to vX.Y.Z* button appears above your name. It downloads the build for
your install type, verifies it against the release's `SHA256SUMS`, installs it and restarts:

- **Windows**: replaces the `.exe` in place (the old one is kept as `<exe>.old` and deleted on the next start).
- **.deb**: runs `pkexec apt-get install` (asks for your password). If that fails, the error shows where the downloaded package is.
- **tar.gz**: replaces the binary if its folder is writable, otherwise opens the release page.
- **Flatpak**: no in-app updates (no check is made); use `flatpak update` or GNOME Software.
- **macOS (Apple Silicon)**: use the in-app update button in `FluxShare.app` to install a newer macOS release and restart. If the app's location cannot be updated, the button opens the release page. Install the first version with this feature from Releases.

Disable with `--no-update-check` or `FLUXSHARE_NO_UPDATE_CHECK=1`.

### Uninstall

- **Windows / tar.gz / macOS**: delete the `fluxshare` file.
- **.deb**: `sudo apt remove fluxshare`
- **Flatpak**: `flatpak uninstall --user io.github.theofbonin.FluxShare` (and `flatpak remote-delete --user fluxshare` to drop the update source).

To also remove your login and settings, delete the folder listed under [Privacy](#privacy-and-your-data).

## Privacy and your data

- FluxShare talks only to Fluxer (login, servers, voice and streams) and to GitHub (update check and download).
  No analytics or tracking.
- Your password is sent only to Fluxer; it is never stored. *Log in with browser* avoids typing it in FluxShare at all.
- Your login token and settings are stored on your computer in `~/.config/fluxshare/` (Flatpak:
  `~/.var/app/io.github.theofbonin.FluxShare/config/fluxshare/`; Windows: `%APPDATA%\fluxshare\`).
  Logging out deletes the token.

## macOS (preview)

Extract the archive and open `FluxShare.app` in Finder. The archive also includes a
`./fluxshare` shortcut for starting the app from Terminal.

The macOS build is new and still being tested. It supports watching streams with audio and sharing a
display or a single window; outgoing macOS shares are video only.

The app is not notarized. If macOS refuses to open it, run `xattr -dr com.apple.quarantine FluxShare.app`
in the unpacked folder once. When you share for the first time, allow *Screen & System Audio
Recording* in System Settings if asked, then pick the display or window in FluxShare's list.

## Windows notes

Windows 10 2004 (build 19041) or newer; Windows 11 recommended (no yellow capture border).

- **Picker**: Windows has no system picker, so FluxShare always shows its own list (screens for
  *Share screen*, windows for *Share window*) before capturing anything.
- **Window audio is automatic**: a window share captures the audio of that window's app
  (browsers: the whole browser). "Choose share audio manually" in settings shows the app list.
  "All apps" captures everything except FluxShare itself. Screen shares send the audio of the one app
  playing besides chat apps like Discord; if several are playing, FluxShare asks. (Linux sends all
  apps' audio except chat apps.)
- **Watched streams' audio** plays on the default output device (follows device changes).
- **While sharing**, FluxShare keeps the display awake. It does not raise its priority by default
  (that made games stutter); `FLUXSHARE_PRIORITY=1` turns on the official app's boost (process
  above normal + GPU scheduling priority high). `FLUXSHARE_NO_PRIORITY=1` disables everything.

## Known limitations

- Tested on Linux (GNOME/Wayland) and Windows. Other Linux desktops should work but are less tested; macOS is a preview.
- Publishes VP8 or H.264 (GPU encoding: NVIDIA only on Linux; Windows not yet tested on real hardware); watches VP8/H.264 streams.
- Channels pinned to P2P calls are not supported (shown as "P2P, unsupported").
- Window shares on Linux: the portal does not say which app owns the window. On GNOME it is found from the window's
  app id, else by comparing the window title with the playing apps' names and titles; otherwise guessed (or picked manually).
- Quality presets above 720p30 are not checked against your Fluxer plan (official clients cap free accounts at 720p30).
- No microphone/voice chat (you join muted).

## Reporting bugs

Open an [issue](https://github.com/theofbonin/fluxshare/issues) with your system, FluxShare version
and what happened. Logs help: run with `FLUXSHARE_DEBUG=1` (Linux/macOS: `FLUXSHARE_DEBUG=1 fluxshare`
in a terminal; Windows: debug logs need a debug build, see [CONTRIBUTING.md](CONTRIBUTING.md)).

## Contributing

Building from source, checks, translations and releases: [CONTRIBUTING.md](CONTRIBUTING.md).
How the code is organized: [ARCHITECTURE.md](ARCHITECTURE.md).

## Code signing policy

Windows releases are signed. Free code signing provided by [SignPath.io](https://about.signpath.io),
certificate by [SignPath Foundation](https://signpath.org).

- Committers and reviewers: [members of this repository](https://github.com/theofbonin/fluxshare/graphs/contributors)
  ([@theofbonin](https://github.com/theofbonin)); every change from others is reviewed in a pull request.
- Approvers: [@theofbonin](https://github.com/theofbonin) approves every signing request.
- Only FluxShare's own `fluxshare.exe`, built from this repository by GitHub Actions, is signed.

Privacy: this program will not transfer any information to other networked systems unless
specifically requested by the user or the person installing or operating it. It connects only to
Fluxer (what you log in to) and GitHub (update check, can be turned off); see
[Privacy and your data](#privacy-and-your-data).

## License

[GNU AGPL-3.0-or-later](LICENSE). Parts of the capture code are adapted from the official Fluxer app
(also AGPL). `vendor/webrtc-sys` is a patched copy of LiveKit's `webrtc-sys` (Apache-2.0, see its `NOTICE.md`).
