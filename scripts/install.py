#!/usr/bin/env python3
"""Build damasmus, install it to ~/.local/bin and make it Cargo's rustc-wrapper.

    scripts/install.py                  build (release), install, set rustc-wrapper
    scripts/install.py --server         also run the cache server under launchd or systemd --user
    scripts/install.py --replace        replace a rustc-wrapper that is already set
    scripts/install.py --debug          use a debug build instead of release
    scripts/install.py --no-build       install whatever is already built
    scripts/install.py --status         wrapper setting, service state and server
    scripts/install.py --uninstall      restore the previous wrapper, remove the service and the binary
"""

import argparse
import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
BIN_DIR = Path.home() / ".local" / "bin"
INSTALLED = BIN_DIR / "damasmus"


def log(msg):
    sys.stdout.write(f"\033[1;34m==>\033[0m {msg}\n")
    sys.stdout.flush()


def warn(msg):
    sys.stdout.write(f"\033[1;33mnote:\033[0m {msg}\n")
    sys.stdout.flush()


def die(msg):
    sys.stderr.write(f"\033[1;31merror:\033[0m {msg}\n")
    sys.exit(1)


def target_dir():
    p = subprocess.run(["cargo", "metadata", "--format-version", "1", "--no-deps",
                        "--manifest-path", str(REPO_ROOT / "Cargo.toml")],
                       capture_output=True, text=True)
    if p.returncode != 0:
        return REPO_ROOT / "target"
    return Path(json.loads(p.stdout)["target_directory"])


def build(profile):
    if not shutil.which("cargo"):
        die("cargo not found; install Rust or pass --no-build")
    log(f"Building damasmus ({profile})")
    args = ["cargo", "build", "--bin", "damasmus", "--manifest-path", str(REPO_ROOT / "Cargo.toml")]
    if profile == "release":
        args.append("--release")
    if subprocess.run(args).returncode != 0:
        die("cargo build failed")


def install_binary(profile):
    built = target_dir() / profile / "damasmus"
    if not built.is_file():
        die(f"damasmus not found at {built} (build first, or drop --no-build)")
    BIN_DIR.mkdir(parents=True, exist_ok=True)
    # A new inode, never a write into the old one: a running server executes the old file, and
    # macOS kills a process whose signed binary changes under it.
    staged = BIN_DIR / ".damasmus.new"
    shutil.copy2(built, staged)
    os.replace(staged, INSTALLED)
    log(f"Installed {INSTALLED}")


def damasmus(*args):
    return subprocess.run([str(INSTALLED), *args]).returncode


def main(argv):
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0],
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--server", action="store_true",
                    help="run the cache server under launchd or systemd --user")
    ap.add_argument("--replace", action="store_true", help="replace a rustc-wrapper that is already set")
    ap.add_argument("--debug", action="store_true", help="use a debug build instead of release")
    ap.add_argument("--no-build", action="store_true", help="install whatever is already built")
    ap.add_argument("--status", action="store_true", help="wrapper setting, service state and server")
    ap.add_argument("--uninstall", action="store_true",
                    help="restore the previous wrapper, remove the service and the binary")
    args = ap.parse_args(argv)

    if args.status or args.uninstall:
        if not INSTALLED.is_file():
            die(f"{INSTALLED} is not installed")
        if args.status:
            return damasmus("install", "--status")
        code = damasmus("uninstall")
        if code == 0:
            INSTALLED.unlink()
            log(f"Removed {INSTALLED}")
        return code

    profile = "debug" if args.debug else "release"
    if not args.no_build:
        build(profile)
    install_binary(profile)

    flags = [*(["--server"] if args.server else []), *(["--replace"] if args.replace else [])]
    code = damasmus("install", *flags)
    if code != 0:
        return code

    if str(BIN_DIR) not in os.environ.get("PATH", "").split(os.pathsep):
        warn(f"{BIN_DIR} is not on your PATH. Cargo uses the full path, so builds work; "
             "add it to run `damasmus` by name")
    print(f"  status:    {Path(__file__).name} --status")
    print(f"  undo:      {Path(__file__).name} --uninstall")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
