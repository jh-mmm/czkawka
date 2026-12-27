set windows-shell := ["powershell.exe", "-NoLogo", "-Command"]
set export := true

# Android related commands require these env variables to be set in your shell:
# export ANDROID_HOME=~/android-sdk
# export ANDROID_NDK_HOME=~/android-sdk/ndk/30.0.16248370

adb := "adb"
apk_package := "io.github.qarmin.cedinia"
apk_activity := "android.app.NativeActivity"
keystore_dir := "cedinia/android/keystore"

default:
    @just --list

##################### DESKTOP & DEV #####################

[group('run')]
run:
    cargo run -p cedinia

[group('run')]
runr:
    cargo run -p cedinia --profile fast_release

[group('test')]
test:
    cargo test --workspace

[group('fix')]
clip:
    cargo clippy --fix --allow-dirty --allow-staged --all-features --all-targets

##################### SETUP #####################

[group('setup')]
doctor:
    #!/usr/bin/env bash
    set -u
    warn() {
        local name="$1" hint="$2"; shift 2
        if "$@" >/dev/null 2>&1; then
            printf "  [OK]      %s\n" "$name"
        else
            printf "  [MISSING] %s  ->  %s\n" "$name" "$hint"
            android_missing=$((android_missing + 1))
        fi
    }
    info() {
        local name="$1"; shift
        if "$@" >/dev/null 2>&1; then
            printf "  [OK]      %s\n" "$name"
        else
            printf "  [OPTIONAL] %s\n" "$name"
        fi
    }
    echo "Android (just android / androidr / android_build*):"
    android_missing=0
    warn "cargo-apk"                             "cargo install cargo-apk --locked (or just setup_android)" cargo apk --help
    warn "rust target aarch64-linux-android"     "rustup target add aarch64-linux-android" bash -c "rustup target list --installed | grep -qx aarch64-linux-android"
    warn "java (JDK 17)"                         "sudo apt install openjdk-17-jdk" bash -c "command -v java"
    warn "keytool (gen_keystores)"               "comes with the JDK" bash -c "command -v keytool"
    warn "ANDROID_HOME is a directory"           "export ANDROID_HOME=\$HOME/android-sdk, see cedinia/TMP_INSTALL.md" bash -c '[ -d "${ANDROID_HOME:-}" ]'
    warn "ANDROID_NDK_HOME is a directory"       "export ANDROID_NDK_HOME=\$ANDROID_HOME/ndk/30.0.16248370" bash -c '[ -d "${ANDROID_NDK_HOME:-}" ]'
    warn "SDK platform + build-tools"            "sdkmanager \"platforms;android-36\" \"build-tools;36.0.0\"" bash -c '[ -d "${ANDROID_HOME:-}/platforms" ] && [ -d "${ANDROID_HOME:-}/build-tools" ]'
    warn "adb (install/run)"                     "sdkmanager platform-tools, add it to PATH" adb --version
    warn "keystore_pass file"                    "echo -n 123456 > keystore_pass (git-ignored)" test -f keystore_pass
    warn "keystores in cedinia/android/keystore" "just gen_keystores" bash -c "test -f cedinia/android/keystore/debug.keystore && test -f cedinia/android/keystore/release.keystore"
    info "gradle (only for the AAB flow)" gradle --version
    if [ "$android_missing" -gt 0 ]; then
        echo "  $android_missing Android requirement(s) missing - see cedinia/TMP_INSTALL.md."
        exit 1
    fi
    echo "All Android requirements present."

# Android build env: cargo-apk, Rust target, SDK/NDK in $ANDROID_HOME, keystores; needs a JDK
[group('setup')]
setup_android:
    #!/usr/bin/env bash
    set -euo pipefail
    SDK="${ANDROID_HOME:-$HOME/android-sdk}"
    NDK_VERSION="30.0.16248370"
    CMDLINE_TOOLS_ZIP="commandlinetools-linux-17093898_latest.zip"

    cargo apk --help >/dev/null 2>&1 || cargo install cargo-apk --locked
    rustup target add aarch64-linux-android

    if ! command -v java >/dev/null 2>&1 || ! command -v keytool >/dev/null 2>&1; then
        echo "JDK missing (needed by sdkmanager and keytool) - install it and re-run:  sudo apt install openjdk-17-jdk"
        exit 1
    fi
    command -v unzip >/dev/null 2>&1 || { echo "unzip missing - sudo apt install unzip"; exit 1; }

    if [ ! -x "$SDK/cmdline-tools/latest/bin/sdkmanager" ]; then
        tmp=$(mktemp -d)
        curl -fL -o "$tmp/tools.zip" "https://dl.google.com/android/repository/$CMDLINE_TOOLS_ZIP"
        mkdir -p "$SDK/cmdline-tools"
        unzip -q "$tmp/tools.zip" -d "$tmp"
        rm -rf "$SDK/cmdline-tools/latest"
        mv "$tmp/cmdline-tools" "$SDK/cmdline-tools/latest"
        rm -rf "$tmp"
    fi

    SDKMANAGER="$SDK/cmdline-tools/latest/bin/sdkmanager"
    yes | "$SDKMANAGER" --sdk_root="$SDK" --licenses >/dev/null || true
    "$SDKMANAGER" --sdk_root="$SDK" "platform-tools" "platforms;android-36" "build-tools;36.0.0" "ndk;$NDK_VERSION"

    [ -f keystore_pass ] || printf '123456' > keystore_pass
    just gen_keystores

    echo ""
    echo "Add to ~/.bashrc (or ~/.zshrc), reload the shell, then run 'just doctor':"
    echo "  export JAVA_HOME=\"$(dirname "$(dirname "$(readlink -f "$(command -v java)")")")\""
    echo "  export ANDROID_HOME=\"$SDK\""
    echo "  export ANDROID_NDK_HOME=\"$SDK/ndk/$NDK_VERSION\""
    echo "  export PATH=\"\$PATH:$SDK/platform-tools:$SDK/cmdline-tools/latest/bin\""

[group('setup')]
setup_sanitizer_android:
    rustup install nightly
    rustup target add aarch64-linux-android --toolchain nightly
    rustup component add llvm-tools-preview --toolchain nightly

##################### ANDROID #####################

[group('android')]
gen_keystores:
    #!/usr/bin/env bash
    set -euo pipefail
    PASS=$(cat keystore_pass)
    mkdir -p {{keystore_dir}}
    [ -f {{keystore_dir}}/debug.keystore ] || keytool -genkey -v \
        -keystore {{keystore_dir}}/debug.keystore \
        -alias debug -keyalg RSA -keysize 2048 -validity 10000 \
        -storepass "$PASS" -keypass "$PASS" \
        -dname "CN=Debug, OU=Debug, O=Debug, L=Debug, S=Debug, C=US" \
        -noprompt
    [ -f {{keystore_dir}}/rdebug.keystore ] || keytool -genkey -v \
        -keystore {{keystore_dir}}/rdebug.keystore \
        -alias rdebug -keyalg RSA -keysize 2048 -validity 10000 \
        -storepass "$PASS" -keypass "$PASS" \
        -dname "CN=Release, OU=Release, O=Release, L=Release, S=Release, C=US" \
        -noprompt
    [ -f {{keystore_dir}}/release.keystore ] || keytool -genkey -v \
        -keystore {{keystore_dir}}/release.keystore \
        -alias release -keyalg RSA -keysize 2048 -validity 10000 \
        -storepass "$PASS" -keypass "$PASS" \
        -dname "CN=Release, OU=Release, O=Release, L=Release, S=Release, C=US" \
        -noprompt

[group('android')]
android_build:
    #!/usr/bin/env bash
    set -euo pipefail
    PASS=$(cat keystore_pass)
    sed -i "s|TO_REPLACE_KEYSTORE_PASSWORD|$PASS|g" cedinia/Cargo.toml
    trap 'sed -i "s|$PASS|TO_REPLACE_KEYSTORE_PASSWORD|g" cedinia/Cargo.toml' EXIT

    cargo apk build -p cedinia --lib
    bash misc/enable_predictive_back_apk.sh target/debug/apk {{keystore_dir}}/debug.keystore "$PASS" 36

[group('android')]
android_build_release:
    #!/usr/bin/env bash
    set -euo pipefail
    PASS=$(cat keystore_pass)
    sed -i "s|TO_REPLACE_KEYSTORE_PASSWORD|$PASS|g" cedinia/Cargo.toml
    trap 'sed -i "s|$PASS|TO_REPLACE_KEYSTORE_PASSWORD|g" cedinia/Cargo.toml' EXIT

    cargo apk build -p cedinia --lib --release
    bash misc/enable_predictive_back_apk.sh target/release/apk {{keystore_dir}}/release.keystore "$PASS" 36

[group('android')]
android_install:
    {{adb}} install -r target/debug/apk/cedinia.apk

[group('android')]
android_install_release:
    {{adb}} install -r target/release/apk/cedinia.apk

[group('android')]
android_run:
    {{adb}} shell am start -n {{apk_package}}/{{apk_activity}}

[group('android')]
android_log:
    {{adb}} logcat -s RustStdoutStderr:V *:S

[group('android')]
android_logc:
    {{adb}} logcat | grep edinia

[group('android')]
android_devices:
    {{adb}} devices -l

[group('android')]
android: android_build android_install android_run

[group('android')]
androidr: android_build_release android_install_release android_run

# Install and launch a prebuilt APK (e.g. downloaded from CI) without building.
[group('android')]
android_manual apk:
    {{adb}} install -r "{{apk}}"
    {{adb}} shell am start -n {{apk_package}}/{{apk_activity}}

# Build, install and launch a debug APK with AddressSanitizer for testing the JNI bridge.
[group('android')]
android_asan smoke="":
    #!/usr/bin/env bash
    set -euo pipefail
    : "${ANDROID_NDK_HOME:?Set ANDROID_NDK_HOME to your NDK (e.g. \$ANDROID_HOME/ndk/30.0.16248370)}"
    ROOT="$(pwd)"
    TRIPLE=aarch64-linux-android
    API=26
    ABI=arm64-v8a

    HOSTTAG=$(ls "$ANDROID_NDK_HOME/toolchains/llvm/prebuilt" | head -n1)
    TOOLBIN="$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/$HOSTTAG/bin"

    GRADLE_APP="$ROOT/cedinia/android/app"
    JNI="$GRADLE_APP/src/main/jniLibs/$ABI"
    RES="$GRADLE_APP/src/main/resources/lib/$ABI"
    cleanup() { rm -rf "$GRADLE_APP/src/main/jniLibs" "$GRADLE_APP/src/main/resources/lib"; }
    trap cleanup EXIT
    cleanup

    export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$TOOLBIN/${TRIPLE}${API}-clang"
    export CC_aarch64_linux_android="$TOOLBIN/${TRIPLE}${API}-clang"
    export CXX_aarch64_linux_android="$TOOLBIN/${TRIPLE}${API}-clang++"
    export AR_aarch64_linux_android="$TOOLBIN/llvm-ar"
    export RUSTFLAGS="-Zsanitizer=address -Cforce-frame-pointers=yes -Cdebuginfo=2"
    cargo +nightly build -p cedinia --lib --target "$TRIPLE"

    mkdir -p "$JNI" "$RES"
    cp "$ROOT/target/$TRIPLE/debug/libcedinia.so" "$JNI/"
    ASAN_RT=$(find "$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/$HOSTTAG/lib/clang" \
        -name "libclang_rt.asan-aarch64-android.so" | head -n1)
    [ -n "$ASAN_RT" ] || { echo "ASan runtime not found in NDK"; exit 1; }
    cp "$ASAN_RT" "$JNI/"
    cp "$ROOT/cedinia/android/asan_wrap.sh" "$RES/wrap.sh"
    if [ "{{smoke}}" = "smoke" ]; then
        sed -i 's|^exec "\$@"|export CEDINIA_ASAN_SMOKETEST=1\nexec "$@"|' "$RES/wrap.sh"
        echo "Smoke test ENABLED: the app will deliberately heap-overflow at startup."
    fi
    chmod +x "$RES/wrap.sh"

    cd "$ROOT/cedinia/android"
    gradle assembleDebug
    {{adb}} install -r app/build/outputs/apk/debug/app-debug.apk
    {{adb}} logcat -c || true
    {{adb}} shell am start -n {{apk_package}}/{{apk_activity}}
    echo "ASan build launched - streaming logcat (Ctrl-C to stop)."
    SYMDIR="$ROOT/target/$TRIPLE/debug"
    NDK_STACK="$ANDROID_NDK_HOME/ndk-stack"
    if [ -x "$NDK_STACK" ]; then
        {{adb}} logcat -v threadtime | tee "$ROOT/target/cedinia-asan-logcat.txt" | "$NDK_STACK" -sym "$SYMDIR" || true
    else
        echo "ndk-stack not found at $NDK_STACK - raw logcat (offsets only); symbolize later with: just android_symbolize <dump>"
        {{adb}} logcat -v threadtime | tee "$ROOT/target/cedinia-asan-logcat.txt" || true
    fi

[group('android')]
android_symbolize dump:
    "$ANDROID_NDK_HOME/ndk-stack" -sym target/aarch64-linux-android/debug -dump {{dump}}

# Build a signed release AAB suitable for Google Play Store upload.
[group('android')]
android_build_aab:
    #!/usr/bin/env bash
    set -euo pipefail
    ROOT="$(pwd)"
    PASS=$(cat keystore_pass)
    CARGO_TOML="$ROOT/cedinia/Cargo.toml"
    sed -i "s|TO_REPLACE_KEYSTORE_PASSWORD|$PASS|g" "$CARGO_TOML"
    trap 'sed -i "s|$PASS|TO_REPLACE_KEYSTORE_PASSWORD|g" "$CARGO_TOML"' EXIT
    export KEYSTORE_PASSWORD="$PASS"
    export KEY_PASSWORD="$PASS"

    rm -rf "$ROOT/cedinia/android/app/src/main/jniLibs"
    rm -rf "$ROOT/cedinia/android/app/src/main/resources/lib"
    rm -f "$ROOT/cedinia.aab"
    rm -rf "$ROOT/cedinia/android/.gradle"
    rm -rf "$ROOT/cedinia/android/app/build"
    rm -rf "$ROOT/cedinia/android/build"

    cargo apk build -p cedinia --lib --release
    mkdir -p "$ROOT/cedinia/android/app/src/main/jniLibs/arm64-v8a"
    cp "$ROOT/target/aarch64-linux-android/release/libcedinia.so" "$ROOT/cedinia/android/app/src/main/jniLibs/arm64-v8a/"
    cd "$ROOT/cedinia/android" && gradle bundleRelease
    cp "$ROOT/cedinia/android/app/build/outputs/bundle/release/app-release.aab" "$ROOT/cedinia.aab"
    echo "AAB built: $ROOT/cedinia.aab"
