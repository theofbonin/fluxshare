#!/usr/bin/env bash
# Builds release artifacts into dist/: Linux tar.gz, .deb, .flatpak bundle, Windows .exe.
# Needs: cargo, cargo-xwin (Windows cross build), dpkg-deb, flatpak with org.freedesktop.Platform//26.08.
set -euo pipefail
cd "$(dirname "$0")/.."
VERSION=$(grep -m1 '^version' Cargo.toml | cut -d'"' -f2)
APP_ID=io.github.theofbonin.FluxShare
PKG=packaging/linux
DIST=dist
rm -rf "$DIST" && mkdir -p "$DIST"

cargo build --release -p fluxshare
cargo xwin build --release --target x86_64-pc-windows-msvc -p fluxshare
BIN=target/release/fluxshare

# Windows
cp target/x86_64-pc-windows-msvc/release/fluxshare.exe "$DIST/fluxshare-$VERSION-windows-x64.exe"

# tar.gz
T=$(mktemp -d)
mkdir -p "$T/fluxshare-$VERSION"
cp "$BIN" README.md "$T/fluxshare-$VERSION/"
cp "$PKG/$APP_ID.desktop" "$PKG/$APP_ID.svg" "$T/fluxshare-$VERSION/"
tar -C "$T" -czf "$DIST/fluxshare-$VERSION-linux-x64.tar.gz" "fluxshare-$VERSION"
rm -rf "$T"

# .deb
D=$(mktemp -d)
install -Dm755 "$BIN" "$D/usr/bin/fluxshare"
install -Dm644 "$PKG/$APP_ID.desktop" "$D/usr/share/applications/$APP_ID.desktop"
install -Dm644 "$PKG/$APP_ID.svg" "$D/usr/share/icons/hicolor/scalable/apps/$APP_ID.svg"
mkdir -p "$D/DEBIAN"
cat > "$D/DEBIAN/control" <<EOF
Package: fluxshare
Version: $VERSION
Architecture: amd64
Maintainer: FluxShare <noreply@github.com>
Depends: libc6 (>= 2.39), libpipewire-0.3-0t64 | libpipewire-0.3-0, libfontconfig1, libxkbcommon0, libwayland-client0
Section: net
Priority: optional
Description: Lightweight Fluxer client for screen sharing
 Log in to Fluxer, join a voice channel, share your screen or a window
 (with that app's audio) and watch other people's streams.
EOF
dpkg-deb --build --root-owner-group "$D" "$DIST/fluxshare-$VERSION-amd64.deb" >/dev/null
rm -rf "$D"

# Flatpak bundle (prebuilt binary on org.freedesktop.Platform)
F=$(mktemp -d)
flatpak build-init "$F/app" "$APP_ID" org.freedesktop.Sdk//26.08 org.freedesktop.Platform//26.08 2>/dev/null \
  || flatpak build-init "$F/app" "$APP_ID" org.freedesktop.Platform//26.08 org.freedesktop.Platform//26.08
install -Dm755 "$BIN" "$F/app/files/bin/fluxshare"
install -Dm644 "$PKG/$APP_ID.desktop" "$F/app/files/share/applications/$APP_ID.desktop"
install -Dm644 "$PKG/$APP_ID.svg" "$F/app/files/share/icons/hicolor/scalable/apps/$APP_ID.svg"
flatpak build-finish "$F/app" --command=fluxshare \
  --share=network --share=ipc --socket=wayland --socket=fallback-x11 --socket=pulseaudio \
  --device=dri --filesystem=xdg-run/pipewire-0 >/dev/null
flatpak build-export "$F/repo" "$F/app" stable >/dev/null
flatpak build-bundle --runtime-repo=https://dl.flathub.org/repo/flathub.flatpakrepo \
  "$F/repo" "$DIST/fluxshare-$VERSION-x86_64.flatpak" "$APP_ID" stable
rm -rf "$F"

(cd "$DIST" && sha256sum * > SHA256SUMS)
ls -la "$DIST"
