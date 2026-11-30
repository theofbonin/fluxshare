#!/usr/bin/env bash
# Builds release artifacts into dist/: Linux tar.gz, .deb, .flatpak bundle, Windows .exe,
# and publishes the Flatpak repo on GitHub Pages (see publish-flatpak-repo.sh; NO_PUSH=1 to skip).
# Needs: cargo, cargo-xwin (Windows cross build), dpkg-deb, flatpak with org.freedesktop.Platform//26.08,
# the repo signing key in ~/.config/fluxshare-release/gnupg.
set -euo pipefail
cd "$(dirname "$0")/.."
VERSION=$(grep -m1 '^version' Cargo.toml | cut -d'"' -f2)
APP_ID=io.github.theofbonin.FluxShare
PKG=packaging/linux
DIST=dist
rm -rf "$DIST" && mkdir -p "$DIST"

cargo build --locked --release -p fluxshare
BIN=target/release/fluxshare

# The native Windows CI job builds its own executable.
if [ "${SKIP_WINDOWS:-0}" != 1 ]; then
  cargo xwin build --locked --release --target x86_64-pc-windows-msvc -p fluxshare
  cp target/x86_64-pc-windows-msvc/release/fluxshare.exe "$DIST/fluxshare-$VERSION-windows-x64.exe"
fi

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
# Refresh the desktop/icon caches so the app shows up in the app grid right away.
printf '%s\n' '#!/bin/sh' \
  'command -v update-desktop-database >/dev/null && update-desktop-database -q /usr/share/applications' \
  'command -v gtk-update-icon-cache >/dev/null && gtk-update-icon-cache -q -t -f /usr/share/icons/hicolor' \
  'exit 0' > "$D/DEBIAN/postinst"
cp "$D/DEBIAN/postinst" "$D/DEBIAN/postrm"
chmod 755 "$D/DEBIAN/postinst" "$D/DEBIAN/postrm"
dpkg-deb --build --root-owner-group "$D" "$DIST/fluxshare-$VERSION-amd64.deb" >/dev/null
rm -rf "$D"

# Flatpak: signed repo on GitHub Pages (pushes gh-pages unless NO_PUSH=1) + bundle that updates from it
if [ "${STANDALONE_FLATPAK:-0}" = 1 ]; then
  packaging/publish-flatpak-repo.sh --standalone "$BIN" "$DIST/fluxshare-$VERSION-x86_64.flatpak"
else
  packaging/publish-flatpak-repo.sh "$BIN" "$DIST/fluxshare-$VERSION-x86_64.flatpak"
fi

(cd "$DIST" && sha256sum * > SHA256SUMS)
ls -la "$DIST"
