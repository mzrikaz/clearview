#!/bin/bash
# Build distributable apps into dist/.
#
#   ./package.sh                 both (Windows is cross-compiled with MinGW)
#   ./package.sh mac [--universal]   dist/ClearView.app (--universal: Apple Silicon + Intel)
#   ./package.sh windows         dist/ClearView-Windows/ClearView.exe (+ .zip)
#
# An ffmpeg placed in packaging/ffmpeg-mac/ffmpeg or packaging/ffmpeg-windows/ffmpeg.exe is
# bundled; otherwise the app uses the ffmpeg installed on the machine.
set -euo pipefail
cd "$(dirname "$0")"
WHAT=${1:-all}
UNIVERSAL=0
[[ "${2:-}" == "--universal" ]] && UNIVERSAL=1
VERSION=$(grep -m1 '^version' Cargo.toml | cut -d'"' -f2)
mkdir -p dist

build_mac() {
  echo "== macOS"
  if [[ $UNIVERSAL == 1 ]]; then
    cargo build --release --target aarch64-apple-darwin
    cargo build --release --target x86_64-apple-darwin
    BIN=target/clearview-universal
    lipo -create target/aarch64-apple-darwin/release/clearview target/x86_64-apple-darwin/release/clearview -output "$BIN"
  else
    cargo build --release
    BIN=target/release/clearview
  fi
  APP=dist/ClearView.app
  rm -rf "$APP"
  mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
  cp "$BIN" "$APP/Contents/MacOS/ClearView"
  cp assets/icon.icns "$APP/Contents/Resources/icon.icns"
  cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleName</key><string>ClearView</string>
  <key>CFBundleDisplayName</key><string>ClearView</string>
  <key>CFBundleIdentifier</key><string>com.mzrikaz.clearview</string>
  <key>CFBundleVersion</key><string>$VERSION</string>
  <key>CFBundleShortVersionString</key><string>$VERSION</string>
  <key>CFBundleExecutable</key><string>ClearView</string>
  <key>CFBundleIconFile</key><string>icon</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>LSMinimumSystemVersion</key><string>14.2</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSScreenCaptureUsageDescription</key><string>ClearView enhances the video playing in the window you pick.</string>
  <key>NSAudioCaptureUsageDescription</key><string>ClearView cleans the sound of the player you pick.</string>
</dict></plist>
PLIST
  if [[ -f packaging/ffmpeg-mac/ffmpeg ]]; then
    cp packaging/ffmpeg-mac/ffmpeg "$APP/Contents/Resources/"
    cp packaging/THIRD_PARTY.txt "$APP/Contents/Resources/"
  fi
  # Ad-hoc signature so macOS remembers the Screen Recording permission for the app.
  codesign --force --deep --sign - "$APP"
}

build_windows() {
  echo "== Windows"
  cargo build --release --target x86_64-pc-windows-gnu
  WIN=dist/ClearView-Windows
  rm -rf "$WIN" dist/ClearView-Windows.zip
  mkdir -p "$WIN"
  cp target/x86_64-pc-windows-gnu/release/clearview.exe "$WIN/ClearView.exe"
  if [[ -f packaging/ffmpeg-windows/ffmpeg.exe ]]; then
    cp packaging/ffmpeg-windows/ffmpeg.exe packaging/THIRD_PARTY.txt "$WIN/"
  fi
  (cd dist && zip -qr ClearView-Windows.zip ClearView-Windows)
}

case "$WHAT" in
  mac) build_mac ;;
  windows) build_windows ;;
  all) build_mac; build_windows ;;
  *) echo "usage: $0 [mac [--universal] | windows | all]"; exit 1 ;;
esac
ls -la dist
