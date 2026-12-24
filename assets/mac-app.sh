#!/bin/bash
# Usage: mac-app.sh <program> <output.app>   Wraps the program as a macOS app.
set -euo pipefail
app="$2"; here="$(cd "$(dirname "$0")" && pwd)"; version="$(sed -n 's/^version = "\(.*\)"/\1/p' "$here/../Cargo.toml" | head -1)"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$1" "$app/Contents/MacOS/opencode-repair"
set="$(mktemp -d)/icon.iconset"; mkdir "$set"
for s in 16 32 128 256; do
  sips -z $s $s "$here/icon.png" --out "$set/icon_${s}x${s}.png" >/dev/null
  sips -z $((s*2)) $((s*2)) "$here/icon.png" --out "$set/icon_${s}x${s}@2x.png" >/dev/null
done
iconutil -c icns "$set" -o "$app/Contents/Resources/icon.icns"
cat > "$app/Contents/Info.plist" <<P
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleName</key><string>OpenCode Repair</string>
<key>CFBundleIdentifier</key><string>io.github.dipson-bot.opencode-repair</string>
<key>CFBundleExecutable</key><string>opencode-repair</string>
<key>CFBundleIconFile</key><string>icon</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleShortVersionString</key><string>$version</string>
<key>NSHighResolutionCapable</key><true/>
</dict></plist>
P
codesign --force --sign - "$app"
