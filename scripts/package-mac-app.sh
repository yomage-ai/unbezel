#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."

RUST_TARGET=""
MAKE_ARCHIVE="${UNBEZEL_ARCHIVE:-0}"
MAKE_DMG="${UNBEZEL_DMG:-0}"
DO_NOTARIZE="${UNBEZEL_NOTARIZE:-0}"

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
    --dmg)
      MAKE_DMG="1"
      shift
      ;;
    --notarize)
      DO_NOTARIZE="1"
      shift
      ;;
    *)
      echo "Usage: $0 [--target <aarch64-apple-darwin|x86_64-apple-darwin>] [--archive] [--dmg] [--notarize]" >&2
      exit 1
      ;;
  esac
done

APP_VERSION="$(awk '/^\[workspace\.package\]/{flag=1;next}/^\[/{flag=0}flag && /^version[[:space:]]*=/{gsub(/"/,"",$3); print $3; exit}' Cargo.toml)"
APP_VERSION="${APP_VERSION:-0.1.0}"
BUILD_NUM="${UNBEZEL_BUILD_NUMBER:-$(git rev-list --count HEAD 2>/dev/null || echo 1)}"

TARGET_DIR="${CARGO_TARGET_DIR:-target}"
if [[ -n "${RUST_TARGET}" ]]; then
  CARGO_ARGS=(build --release --target "${RUST_TARGET}" -p unbezel-app -p unbezel-cli)
  BIN_DIR="${TARGET_DIR}/${RUST_TARGET}/release"
  if [[ "${RUST_TARGET}" == aarch64-* ]]; then
    PLATFORM_ARCH="aarch64"
  else
    PLATFORM_ARCH="x86_64"
  fi
else
  CARGO_ARGS=(build --release -p unbezel-app -p unbezel-cli)
  BIN_DIR="${TARGET_DIR}/release"
  ARCH_RAW="$(uname -m)"
  if [[ "${ARCH_RAW}" == "arm64" ]]; then
    PLATFORM_ARCH="aarch64"
  else
    PLATFORM_ARCH="x86_64"
  fi
fi

echo "[1/3] Building unbezel-app & unbezel-cli v${APP_VERSION} (${PLATFORM_ARCH}, release)..."
cargo "${CARGO_ARGS[@]}" --locked

APP_PARENT="dist"
if [[ "${UNBEZEL_SPLIT_ARCH:-0}" == "1" ]]; then
  APP_PARENT="dist/${PLATFORM_ARCH}"
fi
APP_DIR="${APP_PARENT}/Unbezel.app"
rm -rf "${APP_DIR}"
mkdir -p "${APP_DIR}/Contents/MacOS" "${APP_DIR}/Contents/Resources"

echo "[2/3] Assembling ${APP_DIR}..."
cp "${BIN_DIR}/unbezel-app" "${APP_DIR}/Contents/MacOS/Unbezel"
cp "${BIN_DIR}/unbezel-cli" "${APP_DIR}/Contents/MacOS/unbezel-cli"
strip "${APP_DIR}/Contents/MacOS/Unbezel" "${APP_DIR}/Contents/MacOS/unbezel-cli"
cp LICENSE NOTICE assets/brand/BRAND-LICENSE.txt "${APP_DIR}/Contents/Resources/"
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
  <key>NSHumanReadableCopyright</key>
  <string>Copyright © 2026 Shanghai Yomage Intelligent Technology Co., Ltd.</string>
  <key>NSAppleEventsUsageDescription</key>
  <string>在访达粘贴跨设备文件时，读取当前目标文件夹，以便后台下载完成后自动保存。</string>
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
IS_DEVELOPER_ID=0

if [[ -z "${SIGN_IDENTITY}" ]]; then
  DEV_ID_HASH="$(security find-identity -v -p codesigning 2>/dev/null | awk '/Developer ID Application:/ {print $2; exit}')"
  APPLE_DEV_HASH="$(security find-identity -v -p codesigning 2>/dev/null | awk '/Apple Development:/ {print $2; exit}')"
  if [[ -n "${DEV_ID_HASH}" ]]; then
    SIGN_IDENTITY="${DEV_ID_HASH}"
    IS_DEVELOPER_ID=1
  elif [[ -n "${APPLE_DEV_HASH}" ]]; then
    SIGN_IDENTITY="${APPLE_DEV_HASH}"
  elif security find-identity -v -p codesigning 2>/dev/null | grep -q '"Unbezel Local Dev"'; then
    SIGN_IDENTITY="Unbezel Local Dev"
  else
    SIGN_IDENTITY="-"
  fi
elif [[ "${SIGN_IDENTITY}" != "-" ]]; then
  if security find-identity -v -p codesigning 2>/dev/null | grep -F "${SIGN_IDENTITY}" | grep -q "Developer ID Application:"; then
    IS_DEVELOPER_ID=1
  fi
fi

echo "Using signing identity: ${SIGN_IDENTITY} (Developer ID=${IS_DEVELOPER_ID})"
if [[ "${SIGN_IDENTITY}" == "-" ]]; then
  codesign --force --sign - --identifier "com.yomage.unbezel.cli" "${APP_DIR}/Contents/MacOS/unbezel-cli"
  codesign --force --sign - --entitlements scripts/macos/app.entitlements --identifier "com.yomage.unbezel" "${APP_DIR}"
elif [[ "${IS_DEVELOPER_ID}" == "1" ]]; then
  # Apple notarization requires Hardened Runtime + secure timestamp on every Mach-O binary.
  codesign --force --options runtime --timestamp --sign "${SIGN_IDENTITY}" --identifier "com.yomage.unbezel.cli" "${APP_DIR}/Contents/MacOS/unbezel-cli"
  codesign --force --options runtime --timestamp --sign "${SIGN_IDENTITY}" --entitlements scripts/macos/app.entitlements --identifier "com.yomage.unbezel" "${APP_DIR}/Contents/MacOS/Unbezel"
  codesign --force --options runtime --timestamp --sign "${SIGN_IDENTITY}" --entitlements scripts/macos/app.entitlements --identifier "com.yomage.unbezel" "${APP_DIR}"
else
  codesign --force --sign "${SIGN_IDENTITY}" --identifier "com.yomage.unbezel.cli" "${APP_DIR}/Contents/MacOS/unbezel-cli"
  codesign --force --sign "${SIGN_IDENTITY}" --entitlements scripts/macos/app.entitlements --identifier "com.yomage.unbezel" "${APP_DIR}"
fi
codesign --verify --deep --strict --verbose=2 "${APP_DIR}"

echo ""
echo "Packaged successfully: $(pwd)/${APP_DIR} (v${APP_VERSION})"
ls -lh "${APP_DIR}/Contents/MacOS"

notarize_file() {
  local target_file="$1"
  if [[ "${IS_DEVELOPER_ID}" != "1" ]]; then
    echo "Skipping notarization: requires a 'Developer ID Application' certificate."
    return 0
  fi

  local tmp_dir=""
  local tmp_key=""
  local notary_args=()
  if [[ -n "${APPLE_NOTARY_PROFILE:-}" ]]; then
    notary_args=(--keychain-profile "${APPLE_NOTARY_PROFILE}")
  elif [[ -n "${APPLE_API_KEY_P8_PATH:-}" && -n "${APPLE_API_KEY_ID:-}" && -n "${APPLE_API_ISSUER_ID:-}" ]]; then
    notary_args=(--key "${APPLE_API_KEY_P8_PATH}" --key-id "${APPLE_API_KEY_ID}" --issuer "${APPLE_API_ISSUER_ID}")
  elif [[ -n "${APPLE_API_KEY_P8_BASE64:-}" && -n "${APPLE_API_KEY_ID:-}" && -n "${APPLE_API_ISSUER_ID:-}" ]]; then
    # Clean up any legacy literal template file left behind by BSD mktemp before this fix.
    rm -f "${TMPDIR:-/tmp}/unbezel-notary-XXXXXX.p8" 2>/dev/null || true
    # BSD mktemp requires trailing XXXXXX without a suffix; place key.p8 inside a private temp dir.
    tmp_dir="$(mktemp -d "${TMPDIR:-/tmp}/unbezel-notary-XXXXXX")"
    chmod 700 "${tmp_dir}"
    tmp_key="${tmp_dir}/key.p8"
    printf '%s' "${APPLE_API_KEY_P8_BASE64}" | base64 --decode > "${tmp_key}"
    chmod 600 "${tmp_key}"
    notary_args=(--key "${tmp_key}" --key-id "${APPLE_API_KEY_ID}" --issuer "${APPLE_API_ISSUER_ID}")
  elif [[ -n "${APPLE_ID:-}" && -n "${APPLE_APP_SPECIFIC_PASSWORD:-}" && -n "${APPLE_TEAM_ID:-}" ]]; then
    notary_args=(--apple-id "${APPLE_ID}" --password "${APPLE_APP_SPECIFIC_PASSWORD}" --team-id "${APPLE_TEAM_ID}")
  else
    echo "Skipping notarization: no Apple notarization credentials configured."
    return 0
  fi

  local rc=0
  local attempt
  for attempt in 1 2 3; do
    echo "[+] Submitting ${target_file} to Apple Notary Service (attempt ${attempt}/3)..."
    if xcrun notarytool submit "${target_file}" "${notary_args[@]}" --wait; then
      rc=0
      break
    else
      rc=$?
      if (( attempt < 3 )); then
        echo "[!] Apple Notary submission failed (exit ${rc}); retrying in 15s..." >&2
        sleep 15
      fi
    fi
  done

  if [[ -n "${tmp_dir}" ]]; then
    rm -rf "${tmp_dir}"
  fi
  return "${rc}"
}

if [[ "${MAKE_DMG}" == "1" ]]; then
  DMG_NAME="Unbezel-${APP_VERSION}-darwin-${PLATFORM_ARCH}.dmg"
  DMG_PATH="dist/${DMG_NAME}"
  echo ""
  echo "[+] Creating drag-to-Applications installer ${DMG_PATH}..."
  (
    DMG_WORK="$(mktemp -d "${TMPDIR:-/tmp}/unbezel-dmg.XXXXXX")"
    trap 'rm -rf "${DMG_WORK}"' EXIT
    python3 -m venv "${DMG_WORK}/venv"
    PYTHON="${DMG_WORK}/venv/bin/python"
    "${PYTHON}" -m pip install --disable-pip-version-check --only-binary=:all: \
      --require-hashes -r scripts/macos/dmg-requirements.txt
    xcrun swift scripts/macos/dmg-background.swift "${DMG_WORK}"
    "${PYTHON}" -m dmgbuild -s scripts/macos/dmg-settings.py \
      -D "app=${APP_DIR}" -D "background=${DMG_WORK}/background.png" \
      "Unbezel ${APP_VERSION}" "${DMG_PATH}"
  )

  if [[ "${IS_DEVELOPER_ID}" == "1" ]]; then
    codesign --force --timestamp --sign "${SIGN_IDENTITY}" "${DMG_PATH}"
  fi

  if [[ "${DO_NOTARIZE}" == "1" ]]; then
    notarize_file "${DMG_PATH}"
    if [[ "${IS_DEVELOPER_ID}" == "1" ]]; then
      xcrun stapler staple "${DMG_PATH}"
      xcrun stapler validate "${DMG_PATH}"
      xcrun stapler staple "${APP_DIR}"
      xcrun stapler validate "${APP_DIR}"
      spctl -a -vvv -t execute "${APP_DIR}" || true
    fi
  fi

  shasum -a 256 "${DMG_PATH}" > "${DMG_PATH}.sha256"
  ls -lh "${DMG_PATH}"
  cat "${DMG_PATH}.sha256"
fi

if [[ "${MAKE_ARCHIVE}" == "1" ]]; then
  ARCHIVE_NAME="Unbezel-${APP_VERSION}-darwin-${PLATFORM_ARCH}.tar.gz"
  ARCHIVE_PATH="dist/${ARCHIVE_NAME}"
  echo ""
  echo "[+] Creating auto-update archive ${ARCHIVE_PATH}..."
  COPYFILE_DISABLE=1 tar -czf "${ARCHIVE_PATH}" -C "${APP_PARENT}" Unbezel.app
  shasum -a 256 "${ARCHIVE_PATH}" > "${ARCHIVE_PATH}.sha256"
  ls -lh "${ARCHIVE_PATH}"
  cat "${ARCHIVE_PATH}.sha256"
fi
