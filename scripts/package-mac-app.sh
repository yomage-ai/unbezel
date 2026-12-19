#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."

RUST_TARGET=""
MAKE_ARCHIVE="${UNBEZEL_ARCHIVE:-0}"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --target)
      RUST_TARGET="$2"
      shift 2
      ;;
    --archive)
      MAKE_ARCHIVE="1"
      shift
      ;;
    *)
      echo "Usage: $0 [--target <aarch64-apple-darwin|x86_64-apple-darwin>] [--archive]" >&2
      exit 1
      ;;
  esac
done

APP_VERSION="$(awk '/^\[workspace\.package\]/{flag=1;next}/^\[/{flag=0}flag && /^version[[:space:]]*=/{gsub(/"/,"",$3); print $3; exit}' Cargo.toml)"
APP_VERSION="${APP_VERSION:-0.1.0}"
BUILD_NUM="${UNBEZEL_BUILD_NUMBER:-$(git rev-list --count HEAD 2>/dev/null || echo 1)}"

if [[ -n "${RUST_TARGET}" ]]; then
  CARGO_ARGS=(build --release --target "${RUST_TARGET}" -p unbezel-app -p unbezel-cli)
  BIN_DIR="target/${RUST_TARGET}/release"
  if [[ "${RUST_TARGET}" == aarch64-* ]]; then
    PLATFORM_ARCH="aarch64"
  else
    PLATFORM_ARCH="x86_64"
  fi
else
  CARGO_ARGS=(build --release -p unbezel-app -p unbezel-cli)
  BIN_DIR="target/release"
  ARCH_RAW="$(uname -m)"
  if [[ "${ARCH_RAW}" == "arm64" ]]; then
    PLATFORM_ARCH="aarch64"
  else
    PLATFORM_ARCH="x86_64"
  fi
fi

echo "[1/3] Building unbezel-app & unbezel-cli v${APP_VERSION} (${PLATFORM_ARCH}, release)..."
cargo "${CARGO_ARGS[@]}"

APP_DIR="dist/Unbezel.app"
rm -rf "${APP_DIR}"
mkdir -p "${APP_DIR}/Contents/MacOS" "${APP_DIR}/Contents/Resources"

echo "[2/3] Assembling ${APP_DIR}..."
cp "${BIN_DIR}/unbezel-app" "${APP_DIR}/Contents/MacOS/Unbezel"
cp "${BIN_DIR}/unbezel-cli" "${APP_DIR}/Contents/MacOS/unbezel-cli"
strip "${APP_DIR}/Contents/MacOS/Unbezel" "${APP_DIR}/Contents/MacOS/unbezel-cli"
cp assets/brand/desktop/unbezel.icns "${APP_DIR}/Contents/Resources/unbezel.icns"

cat > "${APP_DIR}/Contents/Info.plist" <<PLIST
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
  <string>${APP_VERSION}</string>
  <key>CFBundleVersion</key>
  <string>${BUILD_NUM}</string>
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
echo "Packaged successfully: $(pwd)/${APP_DIR} (v${APP_VERSION})"
ls -lh "${APP_DIR}/Contents/MacOS"

if [[ "${MAKE_ARCHIVE}" == "1" ]]; then
  ARCHIVE_NAME="Unbezel-${APP_VERSION}-darwin-${PLATFORM_ARCH}.tar.gz"
  ARCHIVE_PATH="dist/${ARCHIVE_NAME}"
  echo ""
  echo "[+] Creating update archive ${ARCHIVE_PATH}..."
  COPYFILE_DISABLE=1 tar -C dist -czf "${ARCHIVE_PATH}" Unbezel.app
  shasum -a 256 "${ARCHIVE_PATH}" > "${ARCHIVE_PATH}.sha256"
  ls -lh "${ARCHIVE_PATH}"
  cat "${ARCHIVE_PATH}.sha256"
fi
