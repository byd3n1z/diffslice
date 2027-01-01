"""Local release gate. Only run this with a binary just built from trusted source."""
import argparse
import hashlib
import os
import platform
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import tomllib

ROOT = Path(__file__).resolve().parent.parent
VERSION = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))["package"]["version"]
TAG = "v" + VERSION
WINDOWS = os.name == "nt"


def check_tag():
    text = (ROOT / "action.yml").read_text(encoding="utf-8")
    match = re.search(r'(?m)^  version:\n    description: .*\n    default: "([^"]+)"', text)
    if not match or match[1] != TAG:
        raise ValueError("action.yml and Cargo.toml differ")
    if os.environ.get("GITHUB_REF_NAME") != TAG:
        raise ValueError("release tag does not match Cargo.toml")
    sha = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
    if sha != os.environ["GITHUB_SHA"]:
        raise ValueError("release checkout does not match the tested SHA")


def target():
    if WINDOWS:
        return "x86_64-pc-windows-msvc"
    if sys.platform == "darwin":
        return ("aarch64" if platform.machine() == "arm64" else "x86_64") + "-apple-darwin"
    return "x86_64-unknown-linux-gnu"


def validate(args, temp):
    triple = args.target or target()
    stem = f"diffslice-{TAG}-{triple}"
    archive = temp / (stem + (".zip" if WINDOWS else ".tar.gz"))
    exe = "diffslice.exe" if WINDOWS else "diffslice"
    prefix = temp / "test install"
    if args.archive_dir:
        shutil.copyfile(args.archive_dir / archive.name, archive)
    else:
        folder = temp / stem
        folder.mkdir()
        shutil.copy2(args.binary.with_suffix(".exe") if WINDOWS else args.binary, folder / exe)
        shutil.make_archive(str(temp / stem), "zip" if WINDOWS else "gztar", temp, stem)
    env = dict(os.environ, DIFFSLICE_VERSION=TAG, DIFFSLICE_INSTALL_DIR=str(prefix),
               DIFFSLICE_ARCHIVE_DIR=str(temp), DIFFSLICE_ADD_TO_PATH="0")
    cmd = (["pwsh", "-NoProfile", "-File", str(ROOT / "scripts/install.ps1")] if WINDOWS
           else ["bash", str(ROOT / "scripts/install.sh")])
    if sys.platform == "darwin" and triple.startswith("x86_64") and target().startswith("aarch64"):
        cmd = ["arch", "-x86_64", *cmd]
    checksum = temp / "SHA256SUMS.txt"
    digest = hashlib.sha256(archive.read_bytes()).hexdigest()
    checksum.write_text(f"{digest}  {archive.name}\n", encoding="utf-8")
    subprocess.run(cmd, env=env, check=True)
    binary = prefix / exe
    if subprocess.check_output([binary, "--version"], text=True).strip() != "diffslice " + VERSION:
        raise ValueError("version mismatch")
    subprocess.run([binary, "--json", "doctor"], check=True, cwd=ROOT, stdout=subprocess.DEVNULL)
    original = binary.read_bytes()
    for bad_hash in ["", "0" * 64 + "  " + archive.name]:
        checksum.write_text(bad_hash, encoding="utf-8")
        if not subprocess.run(cmd, env=env, capture_output=True).returncode or binary.read_bytes() != original:
            raise ValueError("bad checksum accepted or existing installation modified")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    group = parser.add_mutually_exclusive_group(required=True)
    group.add_argument("--check-tag", action="store_true")
    group.add_argument("--binary", type=Path)
    group.add_argument("--archive-dir", type=Path)
    parser.add_argument("--target")
    args = parser.parse_args()
    if args.check_tag:
        check_tag()
    else:
        with tempfile.TemporaryDirectory(prefix="diffslice test ") as tmp:
            validate(args, Path(tmp))
