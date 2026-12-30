#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."

BUILD_RELEASE="${UNBEZEL_ANDROID_RELEASE:-0}"
CLEAN_TARGET="${UNBEZEL_CLEAN_TARGET:-0}"
TARGET_DIR="${CARGO_TARGET_DIR:-target}"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --release)
      BUILD_RELEASE="1"
      shift
      ;;
    --debug)
      BUILD_RELEASE="0"
      shift
      ;;
    --clean-target)
      CLEAN_TARGET="1"
      shift
      ;;
    *)
      echo "Usage: $0 [--release|--debug] [--clean-target]" >&2
      exit 1
      ;;
  esac
done

APP_VERSION="${UNBEZEL_APP_VERSION:-$(awk '/^\[workspace\.package\]/{flag=1;next}/^\[/{flag=0}flag && /^version[[:space:]]*=/{gsub(/"/,"",$3); print $3; exit}' Cargo.toml)}"
APP_VERSION="${APP_VERSION:-0.1.0}"
export UNBEZEL_APP_VERSION="${APP_VERSION}"

if [[ -z "${JAVA_HOME:-}" ]]; then
  if [[ -d "/Applications/Android Studio.app/Contents/jbr/Contents/Home" ]]; then
    export JAVA_HOME="/Applications/Android Studio.app/Contents/jbr/Contents/Home"
  fi
fi

if [[ -z "${ANDROID_HOME:-}" ]]; then
  if [[ -n "${ANDROID_SDK_ROOT:-}" ]]; then
    export ANDROID_HOME="${ANDROID_SDK_ROOT}"
  elif [[ -d "$HOME/Library/Android/sdk" ]]; then
    export ANDROID_HOME="$HOME/Library/Android/sdk"
  elif [[ -d "/usr/local/lib/android/sdk" ]]; then
    export ANDROID_HOME="/usr/local/lib/android/sdk"
  else
    export ANDROID_HOME="$HOME/Android/Sdk"
  fi
fi
export ANDROID_SDK_ROOT="${ANDROID_HOME}"

NDK_DIR="${ANDROID_NDK_HOME:-${ANDROID_NDK_LATEST_HOME:-${ANDROID_NDK_ROOT:-}}}"
if [[ -z "${NDK_DIR}" || ! -d "${NDK_DIR}" ]]; then
  NDK_DIR="$(ls -d "${ANDROID_HOME}"/ndk/* 2>/dev/null | sort -V | tail -n 1 || true)"
fi
if [[ -z "${NDK_DIR}" || ! -d "${NDK_DIR}" ]]; then
  echo "error: Android NDK not found under ${ANDROID_HOME}/ndk" >&2
  exit 1
fi

HOST_TAG="darwin-x86_64"
if [[ "$(uname -s)" == "Linux" ]] && [[ -d "${NDK_DIR}/toolchains/llvm/prebuilt/linux-x86_64" ]]; then
  HOST_TAG="linux-x86_64"
elif [[ ! -d "${NDK_DIR}/toolchains/llvm/prebuilt/${HOST_TAG}" ]]; then
  HOST_TAG="linux-x86_64"
fi
LLVM_BIN="${NDK_DIR}/toolchains/llvm/prebuilt/${HOST_TAG}/bin"

ensure_target() {
  local target="$1"
  if command -v rustup >/dev/null 2>&1; then
    if ! rustup target list --installed | grep -qx "$target"; then
      echo "Installing Rust target $target..."
      rustup target add "$target"
    fi
  fi
}

ensure_target "aarch64-linux-android"
ensure_target "x86_64-linux-android"

echo "[1/4] Cross-compiling libunbezel_android.so v${APP_VERSION} (arm64-v8a)..."
CC_aarch64_linux_android="${LLVM_BIN}/aarch64-linux-android26-clang" \
AR_aarch64_linux_android="${LLVM_BIN}/llvm-ar" \
CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="${LLVM_BIN}/aarch64-linux-android26-clang" \
cargo build --release -p unbezel-android --target aarch64-linux-android

echo "[2/4] Cross-compiling libunbezel_android.so v${APP_VERSION} (x86_64)..."
CC_x86_64_linux_android="${LLVM_BIN}/x86_64-linux-android26-clang" \
AR_x86_64_linux_android="${LLVM_BIN}/llvm-ar" \
CARGO_TARGET_X86_64_LINUX_ANDROID_LINKER="${LLVM_BIN}/x86_64-linux-android26-clang" \
cargo build --release -p unbezel-android --target x86_64-linux-android

echo "[3/4] Staging stripped JNI libraries..."
mkdir -p android/app/src/main/jniLibs/arm64-v8a android/app/src/main/jniLibs/x86_64
cp "${TARGET_DIR}/aarch64-linux-android/release/libunbezel_android.so" android/app/src/main/jniLibs/arm64-v8a/
cp "${TARGET_DIR}/x86_64-linux-android/release/libunbezel_android.so" android/app/src/main/jniLibs/x86_64/
"${LLVM_BIN}/llvm-strip" android/app/src/main/jniLibs/arm64-v8a/libunbezel_android.so
"${LLVM_BIN}/llvm-strip" android/app/src/main/jniLibs/x86_64/libunbezel_android.so

echo "sdk.dir=${ANDROID_HOME}" > android/local.properties

GRADLE_BIN="$(command -v gradle || true)"
if [[ -z "${GRADLE_BIN}" ]]; then
  GRADLE_BIN="$(ls "$HOME"/.gradle/wrapper/dists/gradle-8.14.3-bin/*/gradle-8.14.3/bin/gradle 2>/dev/null | head -n 1 || true)"
fi
if [[ -z "${GRADLE_BIN}" || ! -x "${GRADLE_BIN}" ]]; then
  echo "error: gradle binary not found in PATH or ~/.gradle/wrapper/dists" >&2
  exit 1
fi

mkdir -p dist
if [[ "${BUILD_RELEASE}" == "1" ]]; then
  echo "[4/4] Building Release Android APK v${APP_VERSION} via ${GRADLE_BIN}..."
  (cd android && "${GRADLE_BIN}" --no-daemon assembleRelease)
  SRC_APK="android/app/build/outputs/apk/release/app-release.apk"
  if [[ ! -f "${SRC_APK}" ]]; then
    SRC_APK="$(find android/app/build/outputs/apk/release -maxdepth 1 -name '*.apk' | head -n 1)"
  fi
  OUT_APK="dist/Unbezel-${APP_VERSION}-android.apk"
  cp "${SRC_APK}" "${OUT_APK}"
  cp "${SRC_APK}" dist/Unbezel-android.apk
  if command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "${OUT_APK}" > "${OUT_APK}.sha256"
  else
    sha256sum "${OUT_APK}" > "${OUT_APK}.sha256"
  fi
  echo ""
  echo "Packaged Release APK successfully: $(pwd)/${OUT_APK}"
  ls -lh "${OUT_APK}"
  cat "${OUT_APK}.sha256"
else
  echo "[4/4] Building Debug Android APK v${APP_VERSION} via ${GRADLE_BIN}..."
  (cd android && "${GRADLE_BIN}" --no-daemon assembleDebug)
  cp android/app/build/outputs/apk/debug/app-debug.apk dist/Unbezel-android.apk
  echo ""
  echo "Packaged Debug APK successfully: $(pwd)/dist/Unbezel-android.apk"
  ls -lh dist/Unbezel-android.apk android/app/src/main/jniLibs/*/libunbezel_android.so
fi

if [[ "${CLEAN_TARGET}" == "1" ]]; then
  echo "Cleaning Android Rust cross-compilation targets in ${TARGET_DIR}..."
  cargo clean --target-dir "${TARGET_DIR}" --target aarch64-linux-android --target x86_64-linux-android
fi
