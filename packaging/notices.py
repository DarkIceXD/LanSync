"""Print the license notices of everything in the packages for linux, android or windows."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys

TRIPLES = {
    "linux": ("x86_64-unknown-linux-gnu", "x86_64-unknown-linux-musl"),
    "android": ("aarch64-linux-android", "x86_64-linux-android"),
    "windows": ("x86_64-pc-windows-msvc",),
}
target = sys.argv[1]
here = Path(__file__).parent


def run(*command):
    return subprocess.check_output(command, text=True, cwd=here)


def section(title, *files):
    print(f"\n{title}")
    for file in files:
        print(file.read_text(errors="replace"))


metadata = json.loads(run("cargo", "metadata", "--locked", "--format-version=1",
                          *(f"--filter-platform={triple}" for triple in TRIPLES[target])))
for package in sorted(metadata["packages"], key=lambda package: package["name"]):
    if package["source"]:
        folder = Path(package["manifest_path"]).parent
        section(f"{package['name']} {package['version']}\n{package['license']}", *sorted(
            file for file in folder.iterdir() if file.is_file() and file.name.lower().startswith(
                ("license", "licence", "copying", "notice", "unlicense"))))

section("Rust standard library",
        Path(run("rustc", "--print", "sysroot").strip()) / "share/doc/rust/COPYRIGHT-library.html")
section("NSH", Path(shutil.which("nsh")).resolve().parents[1] / "LICENSE-APACHE")
if target == "linux":
    section("AppImage runtime", Path("/opt/appimage/LICENSE"))
    section("musl libc", here / "musl-COPYRIGHT")
if target == "android":
    section("Android NDK runtime", Path(os.environ["ANDROID_NDK_HOME"])
            / "toolchains/llvm/prebuilt/linux-x86_64/sysroot/NOTICE")
