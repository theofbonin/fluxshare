# Contributing to FluxShare

Bug reports, fixes and translations are welcome. For bigger changes, open an issue first so we can
agree on the approach. FluxShare's goals are low memory use (~25-40 MB idle) and smooth streaming, so
new features need to keep that.

- How the code is organized: [ARCHITECTURE.md](ARCHITECTURE.md). Protocol and research notes: [docs/](docs/README.md).
- Linux and Windows are both shipped: check every change on both (see *Checks* below).
- By contributing you agree that your work is licensed under the [AGPL-3.0-or-later](LICENSE).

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

The first build downloads LiveKit's prebuilt libwebrtc and takes a while; avoid `cargo clean`.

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

## Build (Windows)

Windows 10 2004 (build 19041) or newer.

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

```powershell
git clone https://github.com/theofbonin/fluxshare.git
cd fluxshare
cargo build --release -p fluxshare        # target\release\fluxshare.exe
target\release\fluxshare.exe
$env:FLUXSHARE_DEBUG=1; cargo run -p fluxshare   # debug build: console window with logs
```

Release builds have no console window.

### Cross-checking Windows from Linux

`cargo check --target x86_64-pc-windows-msvc -p capture` works with just
`rustup target add x86_64-pc-windows-msvc`. For `media` and the app (C/C++ build scripts), use
[cargo-xwin](https://github.com/rust-cross/cargo-xwin):
`cargo xwin check --target x86_64-pc-windows-msvc -p fluxshare` (also `cargo xwin clippy`).

## Build (macOS)

On an Apple Silicon Mac, install stable Rust and Xcode 26.3 with the macOS 26 SDK, then:

```sh
cargo build --locked --release -p fluxshare
./target/release/fluxshare
```

The **macOS** GitHub Actions workflow builds an Apple Silicon tarball containing `FluxShare.app`.

## Checks

Before sending a change:

```sh
cargo build -p fluxshare
cargo clippy -p fluxshare --all-targets
cargo test -p fluxshare
cargo xwin check --target x86_64-pc-windows-msvc -p fluxshare
```

## Translations

Every user-visible text must exist in English and Brazilian Portuguese:

- `.slint` text: wrap it in `@tr("...")` and add the Portuguese to
  `app/translations/pt_BR/LC_MESSAGES/fluxshare.po`.
- Text made in Rust: use `tr!("...")` from `app/src/i18n.rs` and add the Portuguese to its `pt()` table.
- `cargo test -p fluxshare i18n` fails on missing, empty or stale translations.
- Portuguese is longer: check the layout with `SCREENSHOT_LANG=pt cargo test -p fluxshare -- --ignored screenshot`
  (writes `target/ui-pt.png`).

## Testing the updater

Debug builds accept `FLUXSHARE_FAKE_VERSION=0.1.0` to pretend to be older.
`cargo test -p fluxshare -- --ignored update::` tests the real GitHub API and the tar.gz replace in a
temp dir (needs network).

## Releasing (maintainers)

Bump `version` in `Cargo.toml`, commit (`Release X.Y.Z`), push master, then start the **Release**
workflow (`.github/workflows/release.yml`): Actions tab → Release → *Run workflow*, or
`gh workflow run release.yml` (pushing the tag `vX.Y.Z` starts it too). It builds Linux and Windows
on GitHub, updates the Flatpak repo and creates the pre-release `vX.Y.Z` with generated notes (edit
them afterwards). *What to build*:

- `linux-windows` (default): no macOS, the fastest.
- `all`: also macOS (arm64); those files are added to the release when they are ready.
- `macos`: only macOS, added to the already published release of that version.

Run it from another branch (`--ref BRANCH`) for a dry run: everything is built, nothing is published.
The Flatpak signing key is the repository secret `FLATPAK_GPG_KEY`
(`gpg --homedir ~/.config/fluxshare-release/gnupg --armor --export-secret-keys | gh secret set FLATPAK_GPG_KEY`).

### Windows code signing

The release workflow sends the Windows `.exe` to [SignPath](https://signpath.io) (free for open
source via SignPath Foundation) and waits up to 2 h for the signing request to be approved on
signpath.io, then publishes the signed file. One-time setup, after the project is accepted:

1. SignPath: link the predefined *GitHub.com* trusted build system to the project, install the
   SignPath GitHub App on this repository, paste `packaging/signpath/artifact-configuration.xml`
   as the project's artifact configuration, and create a CI user with an API token.
2. GitHub repository settings: secret `SIGNPATH_API_TOKEN`; variable `SIGNPATH_ORGANIZATION_ID`
   (and `SIGNPATH_PROJECT_SLUG` / `SIGNPATH_POLICY_SLUG` if not `fluxshare` / `release-signing`).

Without `SIGNPATH_ORGANIZATION_ID` (and on dry runs) the `.exe` is published unsigned. The `.exe`
carries its product name and version (`app/build.rs`), which SignPath checks.

Locally instead: `packaging/build-release.sh` builds everything into `dist/` (Linux binary → tar.gz,
.deb, Flatpak bundle; Windows .exe via `cargo xwin`), then upload with `gh release create vX.Y.Z dist/*`.

It also publishes the Flatpak repo (`packaging/publish-flatpak-repo.sh`): the build is exported,
signed, into an OSTree repo kept in `~/.cache/fluxshare-flatpak/site` (restored from `gh-pages` if
missing; pruned to the last 3 builds, with static deltas), and that site is force-pushed as a single
commit to `gh-pages`, served at <https://theofbonin.github.io/fluxshare/>. The signing key lives in
`~/.config/fluxshare-release/gnupg` (no passphrase, never committed — back it up; losing it means
users must re-add the repo). `NO_PUSH=1` skips the push; run the script alone to republish a binary:
`packaging/publish-flatpak-repo.sh [BINARY] [BUNDLE_OUT]`.
