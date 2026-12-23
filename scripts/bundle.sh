#!/bin/sh
# Builds a release binary and wraps it in "Episode Studio.app" under target/.
# Usage: scripts/bundle.sh [--install]   (--install copies the app to ~/Applications)
set -e
cd "$(dirname "$0")/.."
cargo build --release

APP="target/Episode Studio.app"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS"
cp target/release/episode-studio "$APP/Contents/MacOS/episode-studio"
cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>Episode Studio</string>
  <key>CFBundleDisplayName</key><string>Episode Studio</string>
  <key>CFBundleIdentifier</key><string>io.github.gabrielaranda1.episode-studio</string>
  <key>CFBundleExecutable</key><string>episode-studio</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleVersion</key><string>0.1.0</string>
  <key>CFBundleShortVersionString</key><string>0.1.0</string>
  <key>LSMinimumSystemVersion</key><string>12.0</string>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLIST

if [ "$1" = "--install" ]; then
  mkdir -p "$HOME/Applications"
  rm -rf "$HOME/Applications/Episode Studio.app"
  cp -R "$APP" "$HOME/Applications/"
  echo "Installed to ~/Applications/Episode Studio.app"
else
  echo "Built $APP"
fi
