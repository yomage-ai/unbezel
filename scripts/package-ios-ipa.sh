#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."

if [[ -f "$HOME/.cargo/env" ]]; then
  source "$HOME/.cargo/env"
fi

TEAM_ID="${UNBEZEL_IOS_TEAM:-XY6CR393CC}"
BUNDLE_ID="${UNBEZEL_IOS_BUNDLE_ID:-com.yomage.unbezel.ios}"
EXPORT_METHOD="${UNBEZEL_IOS_EXPORT_METHOD:-debugging}"
BUILD_SIM=0
INSTALL_DEVICE=""
SKIP_RUST=0
UPLOAD_TESTFLIGHT=0
CLEAN_TARGET="${UNBEZEL_CLEAN_TARGET:-0}"
TARGET_DIR="${CARGO_TARGET_DIR:-target}"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --sim)
      BUILD_SIM=1
      shift
      ;;
    --install)
      INSTALL_DEVICE="$2"
      shift 2
      ;;
    --skip-rust)
      SKIP_RUST=1
      shift
      ;;
    --team)
      TEAM_ID="$2"
      shift 2
      ;;
    --method)
      EXPORT_METHOD="$2"
      shift 2
      ;;
    --upload-testflight)
      UPLOAD_TESTFLIGHT=1
      EXPORT_METHOD="app-store-connect"
      shift
      ;;
    --clean-target)
      CLEAN_TARGET="1"
      shift
      ;;
    *)
      echo "Usage: $0 [--sim] [--install <UDID>] [--team <TEAM_ID>] [--method debugging|ad-hoc|app-store-connect] [--upload-testflight] [--skip-rust] [--clean-target]" >&2
      exit 1
      ;;
  esac
done

APP_VERSION="${UNBEZEL_APP_VERSION:-$(awk '/^\[workspace\.package\]/{flag=1;next}/^\[/{flag=0}flag && /^version[[:space:]]*=/{gsub(/"/,"",$3); print $3; exit}' Cargo.toml)}"
APP_VERSION="${APP_VERSION:-0.1.0}"
GIT_COMMIT_COUNT="$(git rev-list --count HEAD 2>/dev/null || echo 0)"
RUN_NUM="${GITHUB_RUN_NUMBER:-0}"
DEFAULT_BUILD_NUM=$(( GIT_COMMIT_COUNT > RUN_NUM ? GIT_COMMIT_COUNT : RUN_NUM ))
BUILD_NUM="${UNBEZEL_BUILD_NUMBER:-${DEFAULT_BUILD_NUM}}"
[[ "${BUILD_NUM}" -gt 0 ]] || BUILD_NUM=1

ensure_target() {
  local target="$1"
  if ! rustup target list --installed | grep -qx "$target"; then
    echo "Installing Rust target $target..."
    rustup target add "$target"
  fi
}

if [[ "$SKIP_RUST" -eq 0 ]]; then
  ensure_target "aarch64-apple-ios"

  echo "[1/4] Cross-compiling libunbezel_ios.a v${APP_VERSION} (aarch64-apple-ios)..."
  IPHONEOS_DEPLOYMENT_TARGET=16.0 cargo build --profile ios-release --locked -p unbezel-ios --target aarch64-apple-ios

  rm -rf ios/Frameworks/UnbezelCore.xcframework
  mkdir -p ios/Frameworks

  if [[ "$UPLOAD_TESTFLIGHT" -eq 1 ]]; then
    echo "[2/4] Skipping simulator slice for TestFlight upload..."
    echo "[3/4] Assembling device-only ios/Frameworks/UnbezelCore.xcframework..."
    xcodebuild -create-xcframework \
      -library "${TARGET_DIR}/aarch64-apple-ios/ios-release/libunbezel_ios.a" \
      -headers crates/unbezel-ios/include \
      -output ios/Frameworks/UnbezelCore.xcframework
    if [[ "${CLEAN_TARGET}" == "1" ]]; then
      echo "Cleaning iOS Rust cross-compilation target in ${TARGET_DIR}..."
      cargo clean --target-dir "${TARGET_DIR}" --profile ios-release --target aarch64-apple-ios
    fi
  else
    ensure_target "aarch64-apple-ios-sim"
    echo "[2/4] Cross-compiling libunbezel_ios.a (aarch64-apple-ios-sim)..."
    IPHONEOS_DEPLOYMENT_TARGET=16.0 cargo build --profile ios-release --locked -p unbezel-ios --target aarch64-apple-ios-sim

    echo "[3/4] Assembling ios/Frameworks/UnbezelCore.xcframework..."
    xcodebuild -create-xcframework \
      -library "${TARGET_DIR}/aarch64-apple-ios/ios-release/libunbezel_ios.a" \
      -headers crates/unbezel-ios/include \
      -library "${TARGET_DIR}/aarch64-apple-ios-sim/ios-release/libunbezel_ios.a" \
      -headers crates/unbezel-ios/include \
      -output ios/Frameworks/UnbezelCore.xcframework
    if [[ "${CLEAN_TARGET}" == "1" ]]; then
      echo "Cleaning iOS Rust cross-compilation targets in ${TARGET_DIR}..."
      cargo clean --target-dir "${TARGET_DIR}" --profile ios-release --target aarch64-apple-ios --target aarch64-apple-ios-sim
    fi
  fi
fi

mkdir -p ios/build dist

if [[ "$BUILD_SIM" -eq 1 ]]; then
  echo "[4/4] Building Universal iPhone/iPad Simulator app..."
  xcodebuild \
    -project ios/UnbezelIOS.xcodeproj \
    -scheme UnbezelIOS \
    -configuration Debug \
    -sdk iphonesimulator \
    -destination "generic/platform=iOS Simulator" \
    -derivedDataPath ios/build/DerivedDataSim \
    ARCHS=arm64 \
    ONLY_ACTIVE_ARCH=NO \
    ENABLE_DEBUG_DYLIB=NO \
    CODE_SIGNING_ALLOWED=NO \
    MARKETING_VERSION="${APP_VERSION}" \
    CURRENT_PROJECT_VERSION="${BUILD_NUM}" \
    build

  SIM_APP="ios/build/DerivedDataSim/Build/Products/Debug-iphonesimulator/Unbezel.app"
  echo ""
  echo "Simulator app built successfully: $(pwd)/$SIM_APP"
  ls -lh "$SIM_APP/Unbezel"
  exit 0
fi

ARCHIVE_PATH="ios/build/UnbezelIOS.xcarchive"
EXPORT_DIR="ios/build/export"
EXPORT_PLIST="ios/build/ExportOptions.generated.plist"

# Optional App Store Connect API Key authentication (enables Xcode Cloud Signing & CI TestFlight upload).
# Bash 3.2 with nounset treats an empty array as unset. Expand it conditionally below.
AUTH_ARGS=()
TMP_P8_DIR=""
TMP_P8=""
cleanup_tmp_p8() {
  if [[ -n "$TMP_P8_DIR" && -d "$TMP_P8_DIR" ]]; then
    rm -rf "$TMP_P8_DIR"
  elif [[ -n "$TMP_P8" && -f "$TMP_P8" ]]; then
    rm -f "$TMP_P8"
  fi
}
trap cleanup_tmp_p8 EXIT

if [[ -n "${APPLE_API_KEY_ID:-}" && -n "${APPLE_API_ISSUER_ID:-}" ]]; then
  if [[ -n "${APPLE_API_KEY_P8_PATH:-}" && -f "${APPLE_API_KEY_P8_PATH}" ]]; then
    AUTH_ARGS=(
      -authenticationKeyPath "${APPLE_API_KEY_P8_PATH}"
      -authenticationKeyID "${APPLE_API_KEY_ID}"
      -authenticationKeyIssuerID "${APPLE_API_ISSUER_ID}"
    )
  elif [[ -n "${APPLE_API_KEY_P8_BASE64:-}" ]]; then
    rm -f "${TMPDIR:-/tmp}/unbezel-asc-key-XXXXXX.p8" 2>/dev/null || true
    TMP_P8_DIR="$(mktemp -d "${TMPDIR:-/tmp}/unbezel-asc-key-XXXXXX")"
    chmod 700 "${TMP_P8_DIR}"
    TMP_P8="${TMP_P8_DIR}/key.p8"
    printf '%s' "${APPLE_API_KEY_P8_BASE64}" | base64 --decode > "${TMP_P8}"
    chmod 600 "${TMP_P8}"
    AUTH_ARGS=(
      -authenticationKeyPath "${TMP_P8}"
      -authenticationKeyID "${APPLE_API_KEY_ID}"
      -authenticationKeyIssuerID "${APPLE_API_ISSUER_ID}"
    )
  fi
fi

DESTINATION_XML=""
EXTRA_PLIST_XML=""
if [[ "$UPLOAD_TESTFLIGHT" -eq 1 ]]; then
  DESTINATION_XML=$'\t<key>destination</key>\n\t<string>upload</string>'
  EXTRA_PLIST_XML=$'\t<key>manageAppVersionAndBuildNumber</key>\n\t<false/>\n\t<key>uploadSymbols</key>\n\t<true/>'
fi

cat > "$EXPORT_PLIST" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>compileBitcode</key>
	<false/>
${DESTINATION_XML}
	<key>method</key>
	<string>${EXPORT_METHOD}</string>
	<key>signingStyle</key>
	<string>automatic</string>
	<key>stripSwiftSymbols</key>
	<true/>
	<key>teamID</key>
	<string>${TEAM_ID}</string>
	<key>thinning</key>
	<string>&lt;none&gt;</string>
${EXTRA_PLIST_XML}
</dict>
</plist>
EOF

rm -rf "$ARCHIVE_PATH" "$EXPORT_DIR"

echo "[4/4] Archiving iOS v${APP_VERSION} (build ${BUILD_NUM}, Team: ${TEAM_ID}, Method: ${EXPORT_METHOD})..."
ARCHIVE_SIGN_ARGS=(
  DEVELOPMENT_TEAM="${TEAM_ID}"
  # Both targets derive their identifier and App Group from this. Overriding
  # PRODUCT_BUNDLE_IDENTIFIER here would give the share extension the app's own identifier.
  UNBEZEL_BUNDLE_ID="${BUNDLE_ID}"
  MARKETING_VERSION="${APP_VERSION}"
  CURRENT_PROJECT_VERSION="${BUILD_NUM}"
)
if [[ "$UPLOAD_TESTFLIGHT" -eq 1 && ${#AUTH_ARGS[@]} -gt 0 ]]; then
  # Archive unsigned when using Cloud Signing; -exportArchive signs with Apple Cloud Distribution cert.
  ARCHIVE_SIGN_ARGS+=(
    CODE_SIGN_STYLE=Automatic
    CODE_SIGNING_ALLOWED=NO
  )
fi

xcodebuild \
  -project ios/UnbezelIOS.xcodeproj \
  -scheme UnbezelIOS \
  -configuration Release \
  -destination "generic/platform=iOS" \
  -archivePath "$ARCHIVE_PATH" \
  "${ARCHIVE_SIGN_ARGS[@]}" \
  ${AUTH_ARGS[@]+"${AUTH_ARGS[@]}"} \
  -allowProvisioningUpdates \
  archive

if [[ "$UPLOAD_TESTFLIGHT" -eq 1 && ${#AUTH_ARGS[@]} -gt 0 ]]; then
  # Export reads the requested entitlements from the archive's signature. An unsigned archive
  # carries none, which would silently drop the App Group shared with the share extension.
  ARCHIVED_APP="$ARCHIVE_PATH/Products/Applications/Unbezel.app"
  sign_with_entitlements() {
    local expanded="ios/build/$(basename "$2")"
    sed "s/\$(UNBEZEL_BUNDLE_ID)/${BUNDLE_ID}/g" "$2" > "$expanded"
    codesign --force --sign - --entitlements "$expanded" "$1"
  }
  sign_with_entitlements "$ARCHIVED_APP/PlugIns/UnbezelShare.appex" ios/UnbezelShare/UnbezelShare.entitlements
  sign_with_entitlements "$ARCHIVED_APP" ios/UnbezelIOS/UnbezelIOS.entitlements
fi

xcodebuild \
  -exportArchive \
  -archivePath "$ARCHIVE_PATH" \
  -exportOptionsPlist "$EXPORT_PLIST" \
  -exportPath "$EXPORT_DIR" \
  ${AUTH_ARGS[@]+"${AUTH_ARGS[@]}"} \
  -allowProvisioningUpdates

if [[ "$UPLOAD_TESTFLIGHT" -eq 1 ]]; then
  echo ""
  echo "Successfully uploaded Unbezel iOS v${APP_VERSION} (build ${BUILD_NUM}) to TestFlight!"
  exit 0
fi

IPA_SRC="$(find "$EXPORT_DIR" -maxdepth 2 -name '*.ipa' | head -n 1)"
if [[ -z "$IPA_SRC" || ! -f "$IPA_SRC" ]]; then
  echo "error: .ipa not found under $EXPORT_DIR" >&2
  exit 1
fi

cp "$IPA_SRC" dist/Unbezel-ios.ipa
echo ""
echo "Packaged Universal iPhone/iPad IPA: $(pwd)/dist/Unbezel-ios.ipa"
ls -lh dist/Unbezel-ios.ipa

if [[ -n "$INSTALL_DEVICE" ]]; then
  echo "Installing onto device $INSTALL_DEVICE..."
  xcrun devicectl device install app --device "$INSTALL_DEVICE" "$ARCHIVE_PATH/Products/Applications/Unbezel.app"
  echo "Launching $BUNDLE_ID on $INSTALL_DEVICE..."
  xcrun devicectl device process launch --device "$INSTALL_DEVICE" "$BUNDLE_ID" || true
fi
