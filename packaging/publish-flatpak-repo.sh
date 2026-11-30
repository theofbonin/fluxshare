#!/usr/bin/env bash
# Publishes the Linux binary to the signed Flatpak repo on GitHub Pages
# (https://theofbonin.github.io/fluxshare/) and optionally writes a .flatpak bundle that
# updates from that repo.
#
# Usage: packaging/publish-flatpak-repo.sh [BINARY] [BUNDLE_OUT]
#   BINARY      default target/release/fluxshare
#   BUNDLE_OUT  if given, also write a single-file bundle there (--repo-url + GPG key embedded)
#   NO_PUSH=1   update the local repo/site only, don't push gh-pages
#
# State (outside git):
#   ~/.config/fluxshare-release/gnupg  signing key (GNUPGHOME, no passphrase, keep a backup!)
#   ~/.cache/fluxshare-flatpak/site    the Pages site; site/repo is the OSTree repo. If missing it
#                                      is restored from the gh-pages branch.
# gh-pages is force-pushed as a single orphan commit each time: the OSTree repo already keeps
# its own history (pruned to depth 3), so git history would only pile up binaries.
set -euo pipefail
cd "$(dirname "$0")/.."
standalone=0
if [ "${1:-}" = --standalone ]; then
  standalone=1
  shift
  [ "$#" -eq 2 ] || { echo "usage: $0 --standalone BINARY BUNDLE_OUT" >&2; exit 1; }
fi
BIN=${1:-target/release/fluxshare}
BUNDLE=${2:-}
APP_ID=io.github.theofbonin.FluxShare
PKG=packaging/linux
# Build the app dir using the prebuilt binary.
F=$(mktemp -d); trap 'rm -rf "$F"' EXIT
flatpak build-init "$F/app" "$APP_ID" org.freedesktop.Sdk//26.08 org.freedesktop.Platform//26.08 2>/dev/null \
  || flatpak build-init "$F/app" "$APP_ID" org.freedesktop.Platform//26.08 org.freedesktop.Platform//26.08
install -Dm755 "$BIN" "$F/app/files/bin/fluxshare"
install -Dm644 "$PKG/$APP_ID.desktop" "$F/app/files/share/applications/$APP_ID.desktop"
install -Dm644 "$PKG/$APP_ID.svg" "$F/app/files/share/icons/hicolor/scalable/apps/$APP_ID.svg"
flatpak build-finish "$F/app" --command=fluxshare \
  --share=network --share=ipc --socket=wayland --socket=fallback-x11 --socket=pulseaudio \
  --device=dri --filesystem=xdg-run/pipewire-0 >/dev/null
if [ "$standalone" = 1 ]; then
  # The release container cannot create a bubblewrap namespace. Validate our icon directly.
  flatpak build-export --disable-sandbox "$F/repo" "$F/app" stable >/dev/null
  flatpak build-bundle --runtime-repo=https://dl.flathub.org/repo/flathub.flatpakrepo \
    "$F/repo" "$BUNDLE" "$APP_ID" stable
  exit 0
fi

BASE_URL=https://theofbonin.github.io/fluxshare
GIT_URL=$(git remote get-url origin)
GIT_USER=(-c user.name="$(git config user.name)" -c user.email="$(git config user.email)")
export GNUPGHOME=${GNUPGHOME:-$HOME/.config/fluxshare-release/gnupg}
SITE=${FLATPAK_SITE:-$HOME/.cache/fluxshare-flatpak/site}
KEY=$(gpg --list-secret-keys --with-colons | awk -F: '/^fpr/{print $10; exit}')
[ -n "$KEY" ] || { echo "no signing key in $GNUPGHOME" >&2; exit 1; }
SIGN=(--gpg-sign="$KEY" --gpg-homedir="$GNUPGHOME")

if [ ! -d "$SITE/repo" ]; then
  rm -rf "$SITE"; mkdir -p "$(dirname "$SITE")"
  git clone --depth 1 --branch gh-pages "$GIT_URL" "$SITE" 2>/dev/null || mkdir -p "$SITE"
  rm -rf "$SITE/.git"
fi

flatpak build-export "${SIGN[@]}" "$SITE/repo" "$F/app" stable >/dev/null
flatpak build-update-repo "${SIGN[@]}" --title=FluxShare --default-branch=stable \
  --generate-static-deltas --prune --prune-depth=3 "$SITE/repo" >/dev/null

gpg --export "$KEY" > "$F/key.gpg"
GPGKEY=$(base64 -w0 "$F/key.gpg")
if [ -n "$BUNDLE" ]; then
  flatpak build-bundle --runtime-repo=https://dl.flathub.org/repo/flathub.flatpakrepo \
    --repo-url="$BASE_URL/repo" --gpg-keys="$F/key.gpg" "$SITE/repo" "$BUNDLE" "$APP_ID" stable
fi

cat > "$SITE/fluxshare.flatpakrepo" <<EOF
[Flatpak Repo]
Title=FluxShare
Url=$BASE_URL/repo/
Homepage=https://github.com/theofbonin/fluxshare
Comment=Lightweight Fluxer client for screen sharing
GPGKey=$GPGKEY
EOF
cat > "$SITE/$APP_ID.flatpakref" <<EOF
[Flatpak Ref]
Name=$APP_ID
Branch=stable
Title=FluxShare
Url=$BASE_URL/repo/
SuggestRemoteName=fluxshare
RuntimeRepo=https://dl.flathub.org/repo/flathub.flatpakrepo
IsRuntime=false
Homepage=https://github.com/theofbonin/fluxshare
GPGKey=$GPGKEY
EOF
cat > "$SITE/index.html" <<EOF
<!doctype html>
<meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>FluxShare Flatpak</title>
<style>body{font:16px/1.5 system-ui,sans-serif;max-width:46rem;margin:2rem auto;padding:0 1rem}code,pre{background:#8882;padding:.1em .3em;border-radius:4px}pre{padding:.8em;overflow-x:auto}</style>
<h1>FluxShare Flatpak</h1>
<p>Install (updates arrive through <code>flatpak update</code> / GNOME Software):</p>
<pre>flatpak install --user $BASE_URL/$APP_ID.flatpakref</pre>
<p>Or open <a href="$APP_ID.flatpakref">$APP_ID.flatpakref</a> with GNOME Software.
Add only the repository: <a href="fluxshare.flatpakrepo">fluxshare.flatpakrepo</a>.
The runtime comes from Flathub.</p>
<p>Other downloads: <a href="https://github.com/theofbonin/fluxshare/releases/latest">GitHub Releases</a>.</p>
EOF
touch "$SITE/.nojekyll"

[ "${NO_PUSH:-0}" = 1 ] && { echo "site updated in $SITE (not pushed)"; exit 0; }
cd "$SITE"
rm -rf .git
git init -q -b gh-pages
git add -A
git "${GIT_USER[@]}" commit -qm "Flatpak repo $(date -u +%F)"
git push -qf "$GIT_URL" gh-pages
rm -rf .git
echo "published $BASE_URL/"
