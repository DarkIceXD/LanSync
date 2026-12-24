"""Print the license notices of everything the packages contain."""
import json
import os
from pathlib import Path
import subprocess

here = Path(__file__).parent


def run(*command):
    return subprocess.check_output(command, text=True, cwd=here)


def section(title, *files):
    print(f"\n{title}")
    for file in files:
        print(file.read_text(errors="replace"))


targets = [f"--filter-platform={triple}" for triple in (
    "x86_64-unknown-linux-gnu", "x86_64-unknown-linux-musl", "aarch64-linux-android", "x86_64-linux-android")]
metadata = json.loads(run("cargo", "metadata", "--locked", "--format-version=1", *targets))
for package in sorted(metadata["packages"], key=lambda package: package["name"]):
    if package["source"]:
        folder = Path(package["manifest_path"]).parent
        section(f"{package['name']} {package['version']}\n{package['license']}", *sorted(
            file for file in folder.iterdir() if file.is_file() and file.name.lower().startswith(
                ("license", "licence", "copying", "notice", "unlicense"))))

toolchain = Path(run("rustc", "--print", "sysroot").strip())
ndk = Path(os.environ["ANDROID_NDK_HOME"]) / "toolchains/llvm/prebuilt/linux-x86_64/sysroot"
section("Rust standard library", toolchain / "share/doc/rust/COPYRIGHT-library.html")
section("musl libc", here / "musl-COPYRIGHT")
section("Android NDK runtime", ndk / "NOTICE")
section("NSH", here / "NSH-LICENSE")
