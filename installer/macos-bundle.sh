#!/usr/bin/env bash
set -euo pipefail

VERSION="${1:?usage: macos-bundle.sh <version> <arch>}"
ARCH="${2:-arm64}"

DIST_DIR="dist"
mkdir -p "$DIST_DIR"

# Bare binaries for in-app macOS auto-update.
cp target/release/penguin-quality "$DIST_DIR/penguin-quality-macos-${ARCH}"
cp target/release/pq-matchsim "$DIST_DIR/pq-matchsim-macos-${ARCH}"
chmod +x "$DIST_DIR/penguin-quality-macos-${ARCH}" "$DIST_DIR/pq-matchsim-macos-${ARCH}"
codesign --force --sign - "$DIST_DIR/penguin-quality-macos-${ARCH}"
codesign --force --sign - "$DIST_DIR/pq-matchsim-macos-${ARCH}"

build_icns() {
  local out_icns="$1"
  local extra_flag="${2:-}"
  local icon_tmp="target/icon-build"
  rm -rf "$icon_tmp"
  mkdir -p "$icon_tmp/AppIcon.iconset"
  if ./target/release/penguin-quality --export-ico "$icon_tmp/app.ico" $extra_flag; then
    if sips -s format png "$icon_tmp/app.ico" --out "$icon_tmp/base.png" >/dev/null 2>&1; then
      for sz in 16 32 64 128 256; do
        sips -z "$sz" "$sz" "$icon_tmp/base.png" --out "$icon_tmp/AppIcon.iconset/icon_${sz}x${sz}.png" >/dev/null 2>&1 || true
      done
      cp "$icon_tmp/AppIcon.iconset/icon_32x32.png" "$icon_tmp/AppIcon.iconset/icon_16x16@2x.png" 2>/dev/null || true
      cp "$icon_tmp/AppIcon.iconset/icon_64x64.png" "$icon_tmp/AppIcon.iconset/icon_32x32@2x.png" 2>/dev/null || true
      cp "$icon_tmp/AppIcon.iconset/icon_256x256.png" "$icon_tmp/AppIcon.iconset/icon_128x128@2x.png" 2>/dev/null || true
      iconutil -c icns "$icon_tmp/AppIcon.iconset" -o "$out_icns" || true
    fi
  fi
}

package_app_dmg() {
  local app_name="$1"
  local bundle_id="$2"
  local bin_name="$3"
  local dmg_name="$4"
  local icon_flag="${5:-}"

  local stage_dir="target/dmg-stage-${bin_name}"
  local app_dir="${stage_dir}/${app_name}.app"
  local dmg_path="${DIST_DIR}/${dmg_name}"

  rm -rf "$stage_dir"
  mkdir -p "$app_dir/Contents/MacOS" "$app_dir/Contents/Resources"

  cp "target/release/${bin_name}" "$app_dir/Contents/MacOS/${bin_name}"
  chmod +x "$app_dir/Contents/MacOS/${bin_name}"

  cat > "$app_dir/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>${app_name}</string>
  <key>CFBundleDisplayName</key><string>${app_name}</string>
  <key>CFBundleIdentifier</key><string>${bundle_id}</string>
  <key>CFBundleVersion</key><string>${VERSION}</string>
  <key>CFBundleShortVersionString</key><string>${VERSION}</string>
  <key>CFBundleExecutable</key><string>${bin_name}</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleIconFile</key><string>AppIcon</string>
  <key>LSMinimumSystemVersion</key><string>13.0</string>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
EOF

  build_icns "$app_dir/Contents/Resources/AppIcon.icns" "$icon_flag"

  # Ad-hoc sign so Apple Silicon macOS allows execution cleanly.
  codesign --force --deep --sign - "$app_dir"

  ln -s /Applications "$stage_dir/Applications"
  rm -f "$dmg_path"
  hdiutil create -volname "${app_name} ${VERSION}" -srcfolder "$stage_dir" -ov -format UDZO "$dmg_path"
}

package_app_dmg \
  "Penguin Quality" \
  "org.team6238.penguinquality" \
  "penguin-quality" \
  "PenguinQuality-${VERSION}-macOS-${ARCH}.dmg"

package_app_dmg \
  "PQ Match Simulator" \
  "org.team6238.penguinquality.matchsim" \
  "pq-matchsim" \
  "PQMatchSimulator-${VERSION}-macOS-${ARCH}.dmg" \
  "--sim"

ls -lh "$DIST_DIR"
