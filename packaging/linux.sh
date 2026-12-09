#!/usr/bin/env bash
set -euo pipefail
umask 022
root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"
version=$(python3 -c 'import json; app = json.load(open("app/nsh.json")); print("{}-{}".format(app["version"], app["build"]))')
target=$(realpath -m "${CARGO_TARGET_DIR:-$root/target}")
out=${LANSYNC_DESKTOP_DIR:-"$root/dist"}
cargo build --release --locked --target x86_64-unknown-linux-musl
cargo build --features linux-window --bin lansync-gui --release --locked --manifest-path app/Cargo.toml --target-dir "$target"
mkdir -p "$out"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
app="$work/LANSync"
mkdir -p "$app/bin"
install -m755 "$target/x86_64-unknown-linux-musl/release/lansync" "$app/bin/lansync"
install -m755 "$target/release/lansync-gui" "$app/lansync-gui"
install -m644 app/linux/lansync.svg README.md "$app/"
python3 packaging/notices.py x86_64-unknown-linux-musl "$app/THIRD-PARTY.txt"
python3 packaging/notices.py x86_64-unknown-linux-gnu "$app/UI-NOTICES.txt" app/Cargo.toml
tar -czf "$out/LANSync-Linux-x86_64.tar.gz" -C "$work" LANSync
deb="$work/deb"
mkdir -p "$deb"/{DEBIAN,usr/lib,usr/bin,usr/share/applications,usr/share/icons/hicolor/scalable/apps}
mv "$app" "$deb/usr/lib/lansync"
ln -s ../lib/lansync/lansync-gui "$deb/usr/bin/lansync-gui"
ln -s ../lib/lansync/bin/lansync "$deb/usr/bin/lansync"
install -m644 app/linux/lansync.desktop "$deb/usr/share/applications/"
install -m644 app/linux/lansync.svg "$deb/usr/share/icons/hicolor/scalable/apps/lansync.svg"
# Record the glibc symbol versions actually linked on this build host.
glibc_min=$(LC_ALL=C readelf --version-info "$deb/usr/lib/lansync/lansync-gui" |
    sed -n 's/^.*Name: GLIBC_\([0-9.]*\) .*/\1/p' | sort -V | tail -1)
: "${glibc_min:?Could not determine the GUI glibc requirement}"
cat >"$deb/DEBIAN/control" <<CONTROL
Package: lansync-desktop
Version: $version
Architecture: amd64
Maintainer: LANSync
Depends: libc6 (>= $glibc_min), libgtk-4-1 (>= 4.14)
Section: utils
Priority: optional
Description: Encrypted local network folder sync
 Pair devices, share folders, and manage one-way push rules with a native desktop UI.
CONTROL
dpkg-deb --root-owner-group --build "$deb" "$out/LANSync-Linux-amd64.deb"
