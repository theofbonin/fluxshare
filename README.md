# FluxShare

A minimal, low-memory native client for [Fluxer](https://fluxer.com) focused on screen sharing:
log in, pick a server and voice channel, share your screen or a window (with one app's audio),
and watch other people's streams. Rust + Slint (software renderer) + LiveKit. ~30 MB RSS idle.

## Build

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

Build without `CUDA_HOME` set (see `crates/media/README.md`: NVDEC costs +150 MB RSS).

## Run

```sh
target/release/fluxshare               # real backend (https://fluxer.com)
target/release/fluxshare --mock        # fake data, no network
target/release/fluxshare --mock-demo   # fake data, logged in and watching a test pattern
FLUXSHARE_DEBUG=1 target/release/fluxshare   # debug logs on stderr
```

Login token and portal restore tokens live in `~/.config/fluxshare/`.

## Known limitations

- Linux only (GNOME/Wayland tested); Windows capture is stubbed.
- Publishes VP8 only (software encode); watches VP8/H.264 streams.
- Channels pinned to P2P calls are not supported (shown as "P2P, unsupported").
- Window shares: the portal does not say which app owns the window, so you pick the audio app manually.
- Quality presets above 720p30 are not checked against your Fluxer plan (official clients cap free accounts at 720p30).
- Watching one stream at a time; no microphone/voice chat (you join muted).
