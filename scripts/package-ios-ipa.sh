#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."

source "$HOME/.cargo/env" 2>/dev/null || true

TEAM_ID="${UNBEZEL_IOS_TEAM:-XY6CR393CC}"
BUNDLE_ID="${UNBEZEL_IOS_BUNDLE_ID:-com.yomage.unbezel.ios}"
EXPORT_METHOD="${UNBEZEL_IOS_EXPORT_METHOD:-debugging}"
BUILD_SIM=0
INSTALL_DEVICE=""
SKIP_RUST=0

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
    *)
      echo "Usage: $0 [--sim] [--install <UDID>] [--team <TEAM_ID>] [--method debugging|ad-hoc|app-store-connect] [--skip-rust]" >&2
      exit 1
      ;;
  esac
done

ensure_target() {
  local target="$1"
  if ! rustup target list --installed | grep -qx "$target"; then
    echo "Installing Rust target $target..."
    rustup target add "$target"
  fi
}

if [[ "$SKIP_RUST" -eq 0 ]]; then
  ensure_target "aarch64-apple-ios"
  ensure_target "aarch64-apple-ios-sim"

  echo "[1/4] Cross-compiling libunbezel_ios.a (aarch64-apple-ios)..."
  IPHONEOS_DEPLOYMENT_TARGET=16.0 cargo build --release -p unbezel-ios --target aarch64-apple-ios

  echo "[2/4] Cross-compiling libunbezel_ios.a (aarch64-apple-ios-sim)..."
  IPHONEOS_DEPLOYMENT_TARGET=16.0 cargo build --release -p unbezel-ios --target aarch64-apple-ios-sim

  echo "[3/4] Assembling ios/Frameworks/UnbezelCore.xcframework..."
  rm -rf ios/Frameworks/UnbezelCore.xcframework
  mkdir -p ios/Frameworks
  xcodebuild -create-xcframework \
    -library target/aarch64-apple-ios/release/libunbezel_ios.a \
    -headers crates/unbezel-ios/include \
    -library target/aarch64-apple-ios-sim/release/libunbezel_ios.a \
    -headers crates/unbezel-ios/include \
    -output ios/Frameworks/UnbezelCore.xcframework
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

cat > "$EXPORT_PLIST" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>compileBitcode</key>
	<false/>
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
</dict>
</plist>
EOF

rm -rf "$ARCHIVE_PATH" "$EXPORT_DIR"

echo "[4/4] Archiving & exporting Universal iPhone/iPad .ipa (Team: $TEAM_ID, Method: $EXPORT_METHOD)..."
xcodebuild \
  -project ios/UnbezelIOS.xcodeproj \
  -scheme UnbezelIOS \
  -configuration Release \
  -destination "generic/platform=iOS" \
  -archivePath "$ARCHIVE_PATH" \
  DEVELOPMENT_TEAM="$TEAM_ID" \
  PRODUCT_BUNDLE_IDENTIFIER="$BUNDLE_ID" \
  -allowProvisioningUpdates \
  archive

xcodebuild \
  -exportArchive \
  -archivePath "$ARCHIVE_PATH" \
  -exportOptionsPlist "$EXPORT_PLIST" \
  -exportPath "$EXPORT_DIR" \
  -allowProvisioningUpdates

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
