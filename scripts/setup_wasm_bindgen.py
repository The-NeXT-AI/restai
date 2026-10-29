#!/usr/bin/env python3
"""Verify an isolated wasm-bindgen tool cache; never use a global CLI by accident."""
import argparse
import os
from pathlib import Path
import re
import subprocess


def matches_version(binary, version):
    try:
        result = subprocess.run([str(binary), "--version"], check=True, capture_output=True, text=True, timeout=10)
    except (OSError, subprocess.CalledProcessError, subprocess.TimeoutExpired):
        return False
    return result.stdout.strip() == f"wasm-bindgen {version}"


def ensure_tool(root, version):
    if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", version):
        raise ValueError("wasm-bindgen version must be an exact numeric MAJOR.MINOR.PATCH")
    root = Path(root).resolve()
    if "\n" in str(root) or "\r" in str(root):
        raise ValueError("tool cache path must fit on one GITHUB_PATH line")
    binary = root / "bin" / ("wasm-bindgen.exe" if os.name == "nt" else "wasm-bindgen")
    if matches_version(binary, version):
        return binary
    # --force also repairs an incomplete cache whose Cargo metadata still says installed.
    subprocess.run(["cargo", "install", "wasm-bindgen-cli", "--version", version,
                    "--locked", "--root", str(root), "--force"], check=True)
    if not matches_version(binary, version):
        raise RuntimeError(f"installed wasm-bindgen does not match required version {version}")
    return binary


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, required=True)
    parser.add_argument("--version", required=True)
    args = parser.parse_args(argv)
    binary = ensure_tool(args.root, args.version)
    if path_file := os.environ.get("GITHUB_PATH"):
        with Path(path_file).open("a", encoding="utf-8", newline="\n") as output:
            output.write(str(binary.parent) + "\n")
    print(f"Verified wasm-bindgen {args.version}: {binary}")


if __name__ == "__main__":
    main()
