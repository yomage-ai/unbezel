#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."

export JAVA_HOME="${JAVA_HOME:-/Applications/Android Studio.app/Contents/jbr/Contents/Home}"
export ANDROID_HOME="${ANDROID_HOME:-$HOME/Library/Android/sdk}"
export ANDROID_SDK_ROOT="$ANDROID_HOME"

NDK_DIR="${ANDROID_NDK_HOME:-$(ls -d "$ANDROID_HOME"/ndk/* 2>/dev/null | sort -V | tail -n 1)}"
if [[ -z "${NDK_DIR}" || ! -d "${NDK_DIR}" ]]; then
  echo "error: Android NDK not found under $ANDROID_HOME/ndk" >&2
  exit 1
fi

HOST_TAG="darwin-x86_64"
if [[ ! -d "$NDK_DIR/toolchains/llvm/prebuilt/$HOST_TAG" ]]; then
  HOST_TAG="linux-x86_64"
fi
LLVM_BIN="$NDK_DIR/toolchains/llvm/prebuilt/$HOST_TAG/bin"

echo "[1/4] Cross-compiling libunbezel_android.so (arm64-v8a)..."
CC_aarch64_linux_android="$LLVM_BIN/aarch64-linux-android26-clang" \
AR_aarch64_linux_android="$LLVM_BIN/llvm-ar" \
CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$LLVM_BIN/aarch64-linux-android26-clang" \
cargo build --release -p unbezel-android --target aarch64-linux-android

echo "[2/4] Cross-compiling libunbezel_android.so (x86_64 for emulators)..."
CC_x86_64_linux_android="$LLVM_BIN/x86_64-linux-android26-clang" \
AR_x86_64_linux_android="$LLVM_BIN/llvm-ar" \
CARGO_TARGET_X86_64_LINUX_ANDROID_LINKER="$LLVM_BIN/x86_64-linux-android26-clang" \
cargo build --release -p unbezel-android --target x86_64-linux-android

echo "[3/4] Staging stripped JNI libraries..."
mkdir -p android/app/src/main/jniLibs/arm64-v8a android/app/src/main/jniLibs/x86_64
cp target/aarch64-linux-android/release/libunbezel_android.so android/app/src/main/jniLibs/arm64-v8a/
cp target/x86_64-linux-android/release/libunbezel_android.so android/app/src/main/jniLibs/x86_64/
"$LLVM_BIN/llvm-strip" android/app/src/main/jniLibs/arm64-v8a/libunbezel_android.so
"$LLVM_BIN/llvm-strip" android/app/src/main/jniLibs/x86_64/libunbezel_android.so

echo "sdk.dir=$ANDROID_HOME" > android/local.properties

GRADLE_BIN="$(command -v gradle || true)"
if [[ -z "$GRADLE_BIN" ]]; then
  GRADLE_BIN="$(ls "$HOME"/.gradle/wrapper/dists/gradle-8.14.3-bin/*/gradle-8.14.3/bin/gradle 2>/dev/null | head -n 1 || true)"
fi
if [[ -z "$GRADLE_BIN" || ! -x "$GRADLE_BIN" ]]; then
  echo "error: gradle binary not found in PATH or ~/.gradle/wrapper/dists" >&2
  exit 1
fi

echo "[4/4] Building Android APK via $GRADLE_BIN..."
(cd android && "$GRADLE_BIN" --no-daemon assembleDebug)

mkdir -p dist
cp android/app/build/outputs/apk/debug/app-debug.apk dist/Unbezel-android.apk
echo ""
echo "Packaged successfully: $(pwd)/dist/Unbezel-android.apk"
ls -lh dist/Unbezel-android.apk android/app/src/main/jniLibs/*/libunbezel_android.so
