#!/usr/bin/env bash
set -euo pipefail

VERSION="${1:?usage: macos-bundle.sh <version> <arch>}"
ARCH="${2:-arm64}"

DIST_DIR="dist"
STAGE_DIR="target/dmg-stage"
APP_DIR="$STAGE_DIR/Penguin Quality.app"
DMG_PATH="$DIST_DIR/PenguinQuality-${VERSION}-macOS-${ARCH}.dmg"

rm -rf "$STAGE_DIR"
mkdir -p "$DIST_DIR" "$APP_DIR/Contents/MacOS" "$APP_DIR/Contents/Resources"

cp target/release/penguin-quality "$APP_DIR/Contents/MacOS/penguin-quality"
chmod +x "$APP_DIR/Contents/MacOS/penguin-quality"

# Bare binaries for in-app macOS auto-update.
cp target/release/penguin-quality "$DIST_DIR/penguin-quality-macos-${ARCH}"
cp target/release/pq-matchsim "$DIST_DIR/pq-matchsim-macos-${ARCH}"
chmod +x "$DIST_DIR/penguin-quality-macos-${ARCH}" "$DIST_DIR/pq-matchsim-macos-${ARCH}"

cat > "$APP_DIR/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>Penguin Quality</string>
  <key>CFBundleDisplayName</key><string>Penguin Quality</string>
  <key>CFBundleIdentifier</key><string>org.team6238.penguinquality</string>
  <key>CFBundleVersion</key><string>${VERSION}</string>
  <key>CFBundleShortVersionString</key><string>${VERSION}</string>
  <key>CFBundleExecutable</key><string>penguin-quality</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleIconFile</key><string>AppIcon</string>
  <key>LSMinimumSystemVersion</key><string>13.0</string>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
EOF

# Build AppIcon.icns from the embedded icon (best-effort).
ICON_TMP="target/icon-build"
rm -rf "$ICON_TMP"
mkdir -p "$ICON_TMP/AppIcon.iconset"
if ./target/release/penguin-quality --export-ico "$ICON_TMP/app.ico"; then
  if sips -s format png "$ICON_TMP/app.ico" --out "$ICON_TMP/base.png" >/dev/null 2>&1; then
    for sz in 16 32 64 128 256; do
      sips -z "$sz" "$sz" "$ICON_TMP/base.png" --out "$ICON_TMP/AppIcon.iconset/icon_${sz}x${sz}.png" >/dev/null 2>&1 || true
    done
    cp "$ICON_TMP/AppIcon.iconset/icon_32x32.png" "$ICON_TMP/AppIcon.iconset/icon_16x16@2x.png" 2>/dev/null || true
    cp "$ICON_TMP/AppIcon.iconset/icon_64x64.png" "$ICON_TMP/AppIcon.iconset/icon_32x32@2x.png" 2>/dev/null || true
    cp "$ICON_TMP/AppIcon.iconset/icon_256x256.png" "$ICON_TMP/AppIcon.iconset/icon_128x128@2x.png" 2>/dev/null || true
    iconutil -c icns "$ICON_TMP/AppIcon.iconset" -o "$APP_DIR/Contents/Resources/AppIcon.icns" || true
  fi
fi

# Ad-hoc sign so Apple Silicon macOS allows execution cleanly.
codesign --force --deep --sign - "$APP_DIR"
codesign --force --sign - "$DIST_DIR/penguin-quality-macos-${ARCH}"
codesign --force --sign - "$DIST_DIR/pq-matchsim-macos-${ARCH}"

ln -s /Applications "$STAGE_DIR/Applications"
rm -f "$DMG_PATH"
hdiutil create -volname "Penguin Quality ${VERSION}" -srcfolder "$STAGE_DIR" -ov -format UDZO "$DMG_PATH"
ls -lh "$DIST_DIR"
