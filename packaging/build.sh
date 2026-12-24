#!/usr/bin/env bash
# Builds the packages in dist/. Run it in the dev container.
# usage: packaging/build.sh [linux] [android]   (default: both)
set -euo pipefail
cd "$(dirname "$0")/../app"
dist=../dist build=build
mkdir -p "$dist" "$build"

linux() {
    local target=x86_64-unknown-linux-musl
    cargo build --locked --release --package lansync --target "$target"
    install -m755 "$(target_dir)/$target/release/lansync" "$dist/lansync"
    nsh package --target linux
    cp .nsh/out/LANSync.tar.gz "$dist/LANSync-Linux-x86_64.tar.gz"
}

android() {
    local sdk="$ANDROID_HOME/platforms/android-34/android.jar" classes="$build/classes"
    rm -rf "$classes"
    mkdir -p "$classes/assets"
    javac -Xlint:-options -source 8 -target 8 -bootclasspath "$ANDROID_HOME/build-tools/35.0.0/core-lambda-stubs.jar:$sdk" \
        -d "$classes" android/src/net/lansync/app/*.java
    cp "$build/THIRD-PARTY.txt" "$classes/assets/"
    jar --create --file "$build/android.jar" -C "$classes" .
    signing_key
    NSH_KEYSTORE_PASSWORD=$(<"$keys/password") nsh package --target android \
        --abi arm64-v8a --abi x86_64 --keystore "$keys/lansync.p12" --key-alias lansync
    cp .nsh/out/LANSync.apk "$dist/"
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

target_dir() { cargo metadata --no-deps --format-version 1 | python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])'; }

python3 ../packaging/notices.py >"$build/THIRD-PARTY.txt"
(($#)) || set -- linux android
for target; do "$target"; done
