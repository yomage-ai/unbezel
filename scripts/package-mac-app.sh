#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."

echo "[1/3] Building unbezel-app & unbezel-cli (release)..."
cargo build --release -p unbezel-app -p unbezel-cli

APP_DIR="dist/Unbezel.app"
rm -rf "${APP_DIR}"
mkdir -p "${APP_DIR}/Contents/MacOS" "${APP_DIR}/Contents/Resources"

echo "[2/3] Assembling ${APP_DIR}..."
cp target/release/unbezel-app "${APP_DIR}/Contents/MacOS/Unbezel"
cp target/release/unbezel-cli "${APP_DIR}/Contents/MacOS/unbezel-cli"
strip "${APP_DIR}/Contents/MacOS/Unbezel" "${APP_DIR}/Contents/MacOS/unbezel-cli"
cp assets/brand/desktop/unbezel.icns "${APP_DIR}/Contents/Resources/unbezel.icns"

cat > "${APP_DIR}/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key>
  <string>zh_CN</string>
  <key>CFBundleDisplayName</key>
  <string>Unbezel</string>
  <key>CFBundleExecutable</key>
  <string>Unbezel</string>
  <key>CFBundleIconFile</key>
  <string>unbezel.icns</string>
  <key>CFBundleIdentifier</key>
  <string>com.yomage.unbezel</string>
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>CFBundleName</key>
  <string>Unbezel</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>0.1.0</string>
  <key>CFBundleVersion</key>
  <string>1</string>
  <key>LSMinimumSystemVersion</key>
  <string>13.0</string>
  <key>NSHighResolutionCapable</key>
  <true/>
  <key>NSLocalNetworkUsageDescription</key>
  <string>Unbezel uses the local network (mDNS + QUIC) to discover and connect your nearby computers.</string>
  <key>NSBonjourServices</key>
  <array>
    <string>_unbezel._udp</string>
  </array>
</dict>
</plist>
PLIST

echo "[3/3] Signing ${APP_DIR}..."
SIGN_IDENTITY="${UNBEZEL_SIGN_IDENTITY:-}"
if [[ -z "${SIGN_IDENTITY}" ]]; then
  # Prefer a valid trusted Apple Development identity so macOS TCC permanently preserves
  # Accessibility & Screen Recording permissions across rebuilds without manual trust overrides.
  APPLE_DEV_HASH="$(security find-identity -v -p codesigning 2>/dev/null | awk '/Apple Development:/ {print $2; exit}')"
  if [[ -n "${APPLE_DEV_HASH}" ]]; then
    SIGN_IDENTITY="${APPLE_DEV_HASH}"
  elif security find-identity -v -p codesigning 2>/dev/null | grep -q '"Unbezel Local Dev"'; then
    SIGN_IDENTITY="Unbezel Local Dev"
  else
    SIGN_IDENTITY="-"
  fi
fi

echo "Using signing identity: ${SIGN_IDENTITY}"
if [[ "${SIGN_IDENTITY}" == "-" ]]; then
  codesign --force --deep --sign - --identifier "com.yomage.unbezel" "${APP_DIR}"
else
  codesign --force --deep --sign "${SIGN_IDENTITY}" --identifier "com.yomage.unbezel" "${APP_DIR}"
fi
codesign --verify --deep --strict "${APP_DIR}"

echo ""
echo "Packaged successfully: $(pwd)/${APP_DIR}"
ls -lh "${APP_DIR}/Contents/MacOS"
