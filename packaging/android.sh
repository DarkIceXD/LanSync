#!/usr/bin/env bash
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
: "${ANDROID_HOME:?Set ANDROID_HOME to the SDK with platform 35 and build-tools 35.0.0}"
: "${ANDROID_NDK_HOME:?Set ANDROID_NDK_HOME to the Android NDK directory}"
aar=$(realpath "${NSH_ANDROID_AAR:?Set NSH_ANDROID_AAR to nsh.aar from the NSH 0.10.0 Android embedding SDK}")
printf '%s  %s\n' 9fc0b6373dbbbbeab8941216e7a612663763fe2611647b791c57dc67acd41af7 "$aar" | sha256sum --check --status || {
    echo "NSH_ANDROID_AAR must be the release nsh.aar from NSH v0.10.0." >&2
    exit 1
}
cd "$root"
target=$(realpath -m "${CARGO_TARGET_DIR:-$root/target}")
out=${LANSYNC_APK_DIR:-"$root/dist"}
keys=${LANSYNC_SIGNING_DIR:-"${XDG_DATA_HOME:-$HOME/.local/share}/lansync-build/signing"}
bt="$ANDROID_HOME/build-tools/35.0.0"
platform="$ANDROID_HOME/platforms/android-35/android.jar"
toolchain="$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/linux-x86_64/bin"
mkdir -p "$out"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir -p "$work"/{java,gen,dex,assets,lib/arm64-v8a,lib/x86_64}
export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$toolchain/aarch64-linux-android26-clang"
export CARGO_TARGET_X86_64_LINUX_ANDROID_LINKER="$toolchain/x86_64-linux-android26-clang"
unzip -p "$aar" classes.jar > "$work/nsh.jar"
for arch in aarch64 x86_64; do
    triple="$arch-linux-android"
    cargo rustc --release --locked --target "$triple" -- -C link-arg=-Wl,-z,max-page-size=16384
    cargo rustc --release --locked --manifest-path app/Cargo.toml --target-dir "$target" --lib --target "$triple" -- -C link-arg=-Wl,-z,max-page-size=16384
    abi="$arch"
    if [[ "$arch" == aarch64 ]]; then abi=arm64-v8a; fi
    cp "$target/$triple/release/lansync" "$work/lib/$abi/liblansync.so"
    cp "$target/$triple/release/liblansync_ui.so" "$work/lib/$abi/libnsh.so"
done
python3 packaging/notices.py aarch64-linux-android "$work/assets/third-party.txt"
python3 packaging/notices.py aarch64-linux-android "$work/assets/ui-notices.txt" app/Cargo.toml
cp packaging/NSH-LICENSE "$work/assets/NSH-LICENSE.txt"
"$bt/aapt2" compile --dir app/android/res -o "$work/resources.zip"
read -r build version < <(python3 -c 'import json; d=json.load(open("app/nsh.json")); print(d["build"], d["version"])')
"$bt/aapt2" link --version-code "$build" --version-name "$version" -I "$platform" --manifest app/android/AndroidManifest.xml --java "$work/gen" -A "$work/assets" -o "$work/app.apk" "$work/resources.zip"
mapfile -t sources < <(find app/android/src "$work/gen" -name '*.java' | sort)
if command -v javac >/dev/null; then compiler=(javac); else compiler=(java -m jdk.compiler/com.sun.tools.javac.Main); fi
"${compiler[@]}" -encoding UTF-8 -source 8 -target 8 -bootclasspath "$bt/core-lambda-stubs.jar:$platform" -classpath "$work/nsh.jar" -d "$work/java" "${sources[@]}"
(cd "$work/java" && zip -q -r "$work/code.jar" .)
"$bt/d8" --release --min-api 26 --lib "$platform" --output "$work/dex" "$work/code.jar" "$work/nsh.jar"
(cd "$work/dex" && zip -q -0 "$work/app.apk" classes*.dex)
(cd "$work" && zip -q -0 app.apk lib/*/*.so)
"$bt/zipalign" -P 16 -f 4 "$work/app.apk" "$work/aligned.apk"

# Preserve the local signing identity for subsequent in-place updates.
umask 077
mkdir -p "$keys"
if [[ ! -f "$keys/lansync.p12" ]]; then
    if [[ ! -f "$keys/password" ]]; then
        python3 -c 'import secrets; print(secrets.token_urlsafe(36))' > "$keys/password"
    fi
    keytool -genkeypair -storetype PKCS12 -keystore "$keys/lansync.p12" -storepass:file "$keys/password" \
        -alias lansync -keyalg RSA -keysize 3072 -validity 10000 -dname "CN=LANSync"
fi
"$bt/apksigner" sign --ks "$keys/lansync.p12" --ks-pass "file:$keys/password" --ks-key-alias lansync \
    --v4-signing-enabled false --out "$out/LANSync.apk" "$work/aligned.apk"
"$bt/apksigner" verify --verbose "$out/LANSync.apk"
