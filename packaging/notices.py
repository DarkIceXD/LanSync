"""Collect third-party notices for a packaged Rust binary."""
import json
from pathlib import Path
import subprocess
import sys
import os

metadata = json.loads(subprocess.check_output(
    ["cargo", "metadata", "--locked", "--all-features", "--format-version", "1", "--filter-platform", sys.argv[1],
     "--manifest-path", sys.argv[3] if len(sys.argv) > 3 else "Cargo.toml"]))
with Path(sys.argv[2]).open("w") as out:
    for item in sorted(metadata["packages"], key=lambda entry: entry["name"]):
        if item["source"] is None:
            continue
        folder = Path(item["manifest_path"]).parent
        out.write(f"\n{item['name']} {item['version']}\n{item['license']}\n")
        for file in sorted(folder.iterdir()):
            if file.is_file() and file.name.lower().startswith(("license", "licence", "copying", "notice", "unlicense")):
                out.write(file.read_text(errors="replace") + "\n")
    sysroot = Path(subprocess.check_output(["rustc", "--print", "sysroot"], text=True).strip())
    std_notice = sysroot / "share/doc/rust/COPYRIGHT-library.html"
    if std_notice.is_file():
        out.write("\nRust standard library\n" + std_notice.read_text())
    if "musl" in sys.argv[1]:
        out.write("\nmusl libc\n" + (Path(__file__).parent/"musl-COPYRIGHT").read_text())
    elif sys.argv[1].endswith("-android") and os.environ.get("ANDROID_NDK_HOME"):
        notice = Path(os.environ["ANDROID_NDK_HOME"])/"toolchains/llvm/prebuilt/linux-x86_64/sysroot/NOTICE"
        if notice.is_file():
            out.write("\nAndroid NDK runtime\n" + notice.read_text(errors="replace"))
