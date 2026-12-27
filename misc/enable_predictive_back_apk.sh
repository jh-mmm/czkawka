#!/usr/bin/env bash
# Repackages a cargo-apk output directory so AndroidManifest.xml declares
# android:enableOnBackInvokedCallback="true" on <application>.
# cargo-apk (ndk-build) does not yet expose that manifest attribute in Cargo.toml,
# but Android 13-15 require it to deliver OnBackInvokedCallback / OnBackAnimationCallback
# predictive back events.
#
# Usage:
#   misc/enable_predictive_back_apk.sh <apk_dir> <keystore_path> <keystore_pass> [target_sdk]

set -euo pipefail

APK_DIR="${1:?Usage: $0 <apk_dir> <keystore_path> <keystore_pass> [target_sdk]}"
KEYSTORE_PATH="${2:?Usage: $0 <apk_dir> <keystore_path> <keystore_pass> [target_sdk]}"
KEYSTORE_PASS="${3:?Usage: $0 <apk_dir> <keystore_path> <keystore_pass> [target_sdk]}"
TARGET_SDK="${4:-36}"

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SDK_ROOT="${ANDROID_HOME:-${ANDROID_SDK_ROOT:-}}"
if [ -z "$SDK_ROOT" ] || [ ! -d "$SDK_ROOT" ]; then
    echo "ANDROID_HOME is not set or does not exist" >&2
    exit 1
fi

BUILD_TOOLS_DIR="$SDK_ROOT/build-tools/${TARGET_SDK}.0.0"
if [ ! -d "$BUILD_TOOLS_DIR" ]; then
    BUILD_TOOLS_DIR="$(find "$SDK_ROOT/build-tools" -mindepth 1 -maxdepth 1 -type d | sort -V | tail -n 1)"
fi
ANDROID_JAR="$SDK_ROOT/platforms/android-${TARGET_SDK}/android.jar"
if [ ! -f "$ANDROID_JAR" ]; then
    ANDROID_JAR="$(find "$SDK_ROOT/platforms" -name android.jar | sort -V | tail -n 1)"
fi

MANIFEST="$APK_DIR/AndroidManifest.xml"
if [ ! -f "$MANIFEST" ]; then
    echo "Missing generated manifest at $MANIFEST" >&2
    exit 1
fi

if ! grep -q 'enableOnBackInvokedCallback' "$MANIFEST"; then
    python3 -c '
import pathlib, sys
p = pathlib.Path(sys.argv[1])
text = p.read_text(encoding="utf-8")
needle = "<application"
idx = text.find(needle)
if idx < 0:
    raise SystemExit("No <application tag found in AndroidManifest.xml")
patched = text[:idx + len(needle)] + " android:enableOnBackInvokedCallback=\"true\"" + text[idx + len(needle):]
p.write_text(patched, encoding="utf-8")
' "$MANIFEST"
fi

ABS_KEYSTORE="$(cd "$(dirname "$KEYSTORE_PATH")" && pwd)/$(basename "$KEYSTORE_PATH")"
RES_DIR="$REPO_ROOT/cedinia/res"

(
    cd "$APK_DIR"
    "$BUILD_TOOLS_DIR/aapt" package -f \
        -F cedinia-unaligned.apk \
        -M AndroidManifest.xml \
        -I "$ANDROID_JAR" \
        -S "$RES_DIR"

    mapfile -t SO_FILES < <(find lib -type f -name '*.so' | sort)
    if [ "${#SO_FILES[@]}" -eq 0 ]; then
        echo "No native .so libraries found under $APK_DIR/lib" >&2
        exit 1
    fi
    "$BUILD_TOOLS_DIR/aapt" add cedinia-unaligned.apk "${SO_FILES[@]}"

    "$BUILD_TOOLS_DIR/zipalign" -f -P 16 4 cedinia-unaligned.apk cedinia.apk
    "$BUILD_TOOLS_DIR/apksigner" sign \
        --ks "$ABS_KEYSTORE" \
        --ks-pass "pass:$KEYSTORE_PASS" \
        cedinia.apk

    "$BUILD_TOOLS_DIR/aapt" dump xmltree cedinia.apk AndroidManifest.xml \
        | grep -q 'enableOnBackInvokedCallback'
)

echo "Patched $APK_DIR/cedinia.apk with android:enableOnBackInvokedCallback=\"true\""
