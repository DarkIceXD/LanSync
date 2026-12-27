#!/usr/bin/env bash
# Builds packages into dist/.
# usage: packaging/build.sh [linux] [android] [windows]
# The dev container builds linux and android, which is the default. Git Bash on Windows builds windows.
set -euo pipefail
cd "$(dirname "$0")/../app"
export PYTHONUTF8=1
dist=../dist

linux() {
    command_line x86_64-unknown-linux-musl lansync
    nsh package --target linux --format appimage
    cp .nsh/out/LANSync-x86_64.AppImage "$dist/"
}

windows() {
    # Runs without the Visual C++ runtime, as the app does.
    export CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS="-C target-feature=+crt-static"
    command_line x86_64-pc-windows-msvc lansync.exe
    rm -f .nsh/out/LANSync-setup.exe # nsh only warns when Inno Setup is missing.
    nsh package --target windows
    cp .nsh/out/LANSync-setup.exe "$dist/"
}

android() {
    local classes=build/classes
    rm -rf "$classes"
    mkdir -p "$classes/assets"
    javac --release 8 -classpath "$ANDROID_HOME/platforms/android-34/android.jar" \
        -d "$classes" android/src/net/lansync/app/*.java
    cp build/THIRD-PARTY.txt "$classes/assets/"
    jar --create --file build/android.jar -C "$classes" .
    signing_key
    NSH_KEYSTORE_PASSWORD=$(<"$keys/password") nsh package --target android \
        --abi arm64-v8a --abi x86_64 --keystore "$keys/lansync.p12" --key-alias lansync
    cp .nsh/out/LANSync.apk "$dist/"
}

command_line() {
    cargo build --locked --release --package lansync --target "$1"
    cp "${CARGO_TARGET_DIR:-../target}/$1/release/$2" "$dist/"
}

# Android only installs updates signed with the same key, so keep it.
signing_key() {
    keys=${LANSYNC_SIGNING_DIR:-"${XDG_DATA_HOME:-$HOME/.local/share}/lansync-build/signing"}
    [[ -f "$keys/lansync.p12" ]] && return
    (
        umask 077
        mkdir -p "$keys"
        [[ -f "$keys/password" ]] || head -c 27 /dev/urandom | base64 >"$keys/password"
        keytool -genkeypair -storetype PKCS12 -keystore "$keys/lansync.p12" -storepass:file "$keys/password" \
            -alias lansync -keyalg RSA -keysize 3072 -validity 10000 -dname "CN=LANSync"
    )
}

(($#)) || set -- linux android
mkdir -p "$dist" build
for target; do
    python3 ../packaging/notices.py "$target" >build/THIRD-PARTY.txt
    "$target"
done
