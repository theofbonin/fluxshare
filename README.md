# FluxShare

A minimal, low-memory native client for [Fluxer](https://fluxer.com) focused on screen sharing:
log in, pick a server and voice channel, share your screen (with all apps' audio) or a window (with one app's audio),
and watch other people's streams. Rust + Slint (software renderer) + LiveKit. ~25 MB RSS idle.

Settings: stream quality (720p30 by default / 1080p30 / 1080p60), encoder (Auto by default, VP8,
H.264, or H.264 on an NVIDIA GPU on Linux), manual audio picker, and an optional preview of
your own stream. Auto = VP8 at 720p; at 1080p the NVIDIA encoder when there is one, else VP8. The
status line shows what is really used (e.g. "Auto → VP8"). If H.264/NVIDIA stops producing frames
mid-share, the stream is republished in VP8 within a few seconds.
"Hardware video decoding" (off by default) decodes watched streams on the GPU (Linux: NVIDIA
NVDEC; Windows: Media Foundation/DXVA, H.264): less CPU, ~100 MB more RAM while watching, automatic
fallback to software decoding. See `docs/gpu-decoding.md`.

Language: English or Brazilian Portuguese, following the system language; change it in Settings.

## Getting started

FluxShare is a lightweight app made for one thing: sharing your screen (and watching streams) on
[Fluxer](https://fluxer.com). Everything else, like creating an account, creating or joining a
community, or changing its settings, is done in the official Fluxer app or website.

**1. Create a Fluxer account in your browser.** Go to [fluxer.com/register](https://fluxer.com/register)
(or click *Create account* in FluxShare), choose *Register an account*, fill in the form and log in.

![Fluxer start page](docs/tutorial/2-fluxer-welcome.png)
![Fluxer sign-up form](docs/tutorial/3-fluxer-register.png)

**2. Create or join a community.** In Fluxer, click the **+** on the left, then choose
*Create community* to make your own or *Join community* to enter one you were invited to.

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

### Updates

FluxShare checks GitHub releases (pre-releases included) shortly after start and every hour. When a
newer one exists, an *Update to vX.Y.Z* button appears above your name. It downloads the build for
your install type, verifies it against the release's `SHA256SUMS`, installs it and restarts:

- **Windows**: replaces the `.exe` in place (the old one is kept as `<exe>.old` and deleted on the next start).
- **.deb**: runs `pkexec apt-get install` (asks for your password). If that fails, the error shows where the downloaded package is.
- **tar.gz**: replaces the binary if its folder is writable, otherwise opens the release page.
- **Flatpak**: no in-app updates (no check is made).

Disable with `--no-update-check` or `FLUXSHARE_NO_UPDATE_CHECK=1`. Developers: debug builds accept
`FLUXSHARE_FAKE_VERSION=0.1.0` to pretend to be older; `cargo test -p fluxshare -- --ignored update::`
tests the real API and the tar.gz replace in a temp dir (network).

## Build (Linux)

Debian 13 packages:

```sh
sudo apt install libpipewire-0.3-dev libspa-0.2-dev libclang-dev clang libfontconfig-dev libxkbcommon-dev libwayland-dev
```

`webrtc-sys` needs clang ≥ 21 (Debian ships 19), so the build uses Chromium's own clang from
`tools/clang/` (gitignored, ~70 MB). `.cargo/config.toml` already points `CXX` at it. Fetch it once:

```sh
mkdir -p tools/clang && curl -sSL https://commondatastorage.googleapis.com/chromium-browser-clang/Linux_x64/clang-llvmorg-23-init-10931-g20b6ec66-11.tar.xz | tar xJ -C tools/clang
```

Then:

```sh
cargo build --release -p fluxshare     # target/release/fluxshare
```

Optional NVIDIA encoder (Linux): put just the CUDA headers in `~/.local/cuda/include` (or set
`CUDA_HOME`) before building. It is loaded only while sharing with that encoder selected; without
the headers the option is simply hidden. The same headers enable NVIDIA hardware decoding. See
`crates/media/README.md`.

## Run

```sh
target/release/fluxshare               # real backend (https://fluxer.com)
target/release/fluxshare --mock        # fake data, no network
target/release/fluxshare --mock-demo   # fake data, logged in and watching a test pattern
FLUXSHARE_DEBUG=1 target/release/fluxshare   # debug logs on stderr
```

Login token and portal restore tokens live in `~/.config/fluxshare/` (Windows: `%APPDATA%\fluxshare\`).

## macOS

The experimental macOS build supports watching streams with audio and sharing a
display or individual window. Outgoing macOS shares contain video only.

On an Apple Silicon or Intel Mac, install stable Rust and Xcode 26.3 with the macOS 26 SDK, then build and run from the repository:

```sh
cargo build --locked --release -p fluxshare
./target/release/fluxshare
```

When sharing for the first time, grant Screen & System Audio Recording permission
in System Settings if macOS prompts for it. Then select the display or window
from the FluxShare picker.

The **macOS** GitHub Actions workflow builds both architectures and uploads separate
tarballs. Extract the matching tarball and run `./fluxshare` from the extracted
directory.

## Windows

Windows 10 2004 (build 19041) or newer; Windows 11 recommended (no yellow capture border).

### Prerequisites

1. **Rust** with the MSVC toolchain: install from <https://rustup.rs> (default host
   `x86_64-pc-windows-msvc`).
2. **Visual Studio 2022 Build Tools** (or Visual Studio), workload *Desktop development with C++*
   (MSVC v143 + a Windows 11 SDK). `webrtc-sys` compiles its C++ glue with MSVC's `cl.exe`.
   No LLVM/clang is needed on Windows (the clang ≥ 21 requirement is Linux-only).
3. **Git**, and ~3 GB free disk (the first build downloads LiveKit's prebuilt libwebrtc for Windows).

`.cargo/config.toml` already handles Windows: `CXX` (the Linux clang path) is overridden by
`CXX_x86_64_pc_windows_msvc = "cl.exe"`, and `+crt-static` is set for the MSVC target because
LiveKit's libwebrtc uses the static CRT (without it, linking fails with a `RuntimeLibrary` mismatch).
If `cl.exe` is not found, build from the *x64 Native Tools Command Prompt for VS 2022*.

### Build and run

```powershell
git clone <this repo> fluxshare
cd fluxshare
cargo build --release -p fluxshare        # target\release\fluxshare.exe
target\release\fluxshare.exe
$env:FLUXSHARE_DEBUG=1; cargo run -p fluxshare   # debug build: console window with logs
```

Release builds have no console window. Login token and settings live in `%APPDATA%\fluxshare\`.

### What is different on Windows

- **Picker**: Windows has no system picker, so FluxShare always shows its own list (screens for
  *Share screen*, even if there is only one; windows for *Share window*) before capturing anything. Capture uses Windows.Graphics.Capture, with the cursor,
  no yellow border (Windows 11), frames downscaled on the GPU to the stream size before readback.
- **Window audio is automatic**: a window share captures the audio of that window's process tree
  (browsers: the whole browser). "Choose share audio manually" in settings shows the app list.
  "All apps" captures everything except FluxShare itself. Screen shares send the audio of the one app
  playing besides chat apps like Discord; if several are playing, FluxShare asks. (Linux sends all
  apps' audio except chat apps.)
- **Watched streams' audio** plays on the default output device (follows device changes).
- **While sharing**, FluxShare keeps the display awake. It does not raise its priority by default
  (that made games stutter); `FLUXSHARE_PRIORITY=1` turns on the official app's boost (process
  above normal + GPU scheduling priority high). `FLUXSHARE_NO_PRIORITY=1` disables everything.

### Cross-checking from Linux (developers)

`cargo check --target x86_64-pc-windows-msvc -p capture` works with just
`rustup target add x86_64-pc-windows-msvc`. For `media`/the app (C/C++ build scripts), use
[cargo-xwin](https://github.com/rust-cross/cargo-xwin): `cargo xwin build --target x86_64-pc-windows-msvc -p fluxshare`.

## Releasing

Bump `version` in `Cargo.toml`, commit (`Release X.Y.Z`), push master, then start the **Release**
workflow (`.github/workflows/release.yml`): Actions tab → Release → *Run workflow*, or
`gh workflow run release.yml` (pushing the tag `vX.Y.Z` starts it too). It builds Linux and Windows
on GitHub, updates the Flatpak repo and creates the pre-release `vX.Y.Z` with generated notes (edit
them afterwards). *What to build*:

- `linux-windows` (default): no macOS, the fastest.
- `all`: also macOS (arm64 + x86_64); those files are added to the release when they are ready.
- `macos`: only macOS, added to the already published release of that version.

Run it from another branch (`--ref BRANCH`) for a dry run: everything is built, nothing is published.
The Flatpak signing key is the repository secret `FLATPAK_GPG_KEY`
(`gpg --homedir ~/.config/fluxshare-release/gnupg --armor --export-secret-keys | gh secret set FLATPAK_GPG_KEY`).

Locally instead: `packaging/build-release.sh` builds everything into `dist/` (Linux binary → tar.gz,
.deb, Flatpak bundle; Windows .exe via `cargo xwin`), then upload with `gh release create vX.Y.Z dist/*`.

It also publishes the Flatpak repo (`packaging/publish-flatpak-repo.sh`): the build is exported,
signed, into an OSTree repo kept in `~/.cache/fluxshare-flatpak/site` (restored from `gh-pages` if
missing; pruned to the last 3 builds, with static deltas), and that site is force-pushed as a single
commit to `gh-pages`, served at <https://theofbonin.github.io/fluxshare/>. The signing key lives in
`~/.config/fluxshare-release/gnupg` (no passphrase, never committed — back it up; losing it means
users must re-add the repo). `NO_PUSH=1` skips the push; run the script alone to republish a binary:
`packaging/publish-flatpak-repo.sh [BINARY] [BUNDLE_OUT]`.

## Known limitations

- Linux tested on GNOME/Wayland. Windows support is new and not yet tested on real hardware.
- Publishes VP8 or H.264 (NVIDIA hardware encoding on Linux only); watches VP8/H.264 streams.
- Channels pinned to P2P calls are not supported (shown as "P2P, unsupported").
- Window shares on Linux: the portal does not say which app owns the window, so the audio app is guessed (or picked manually).
- Quality presets above 720p30 are not checked against your Fluxer plan (official clients cap free accounts at 720p30).
- Watching one stream at a time; no microphone/voice chat (you join muted).
