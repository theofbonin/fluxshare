#!/usr/bin/env bash
# Package the compiled Apple Silicon executable as an app with a Finder/Dock icon.
set -euo pipefail
cd "$(dirname "$0")/../.."
binary=$1
archive=$2
version=$(grep -m1 '^version' Cargo.toml | cut -d'"' -f2)
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
bundle="$stage/FluxShare.app"
mkdir -p "$bundle/Contents/MacOS" "$bundle/Contents/Resources" "$(dirname "$archive")"
install -m 755 "$binary" "$bundle/Contents/MacOS/fluxshare"
install -m 644 packaging/macos/FluxShare.icns "$bundle/Contents/Resources/FluxShare.icns"
cat > "$bundle/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleIdentifier</key>
    <string>io.github.theofbonin.FluxShare</string>
    <key>CFBundleName</key>
    <string>FluxShare</string>
    <key>CFBundleDisplayName</key>
    <string>FluxShare</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleExecutable</key>
    <string>fluxshare</string>
    <key>CFBundleIconFile</key>
    <string>FluxShare.icns</string>
    <key>CFBundleShortVersionString</key>
    <string>$version</string>
    <key>CFBundleVersion</key>
    <string>$version</string>
    <key>NSHighResolutionCapable</key>
    <true/>
</dict>
</plist>
EOF
plutil -lint "$bundle/Contents/Info.plist"
codesign --force --sign - "$bundle"
codesign --verify --strict "$bundle"
ln -s FluxShare.app/Contents/MacOS/fluxshare "$stage/fluxshare"
tar -czf "$archive" -C "$stage" FluxShare.app fluxshare
