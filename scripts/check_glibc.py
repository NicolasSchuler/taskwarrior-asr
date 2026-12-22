"""Fail when a Linux release binary needs a newer glibc than the .deb declares.

The release workflow builds the Linux binaries in an old-glibc container
(scripts/build-linux-release.sh). The oldest glibc they support is written down once, as
`libc6 (>= X.Y)` in `[package.metadata.deb].depends` in Cargo.toml; the .rpm computes its
own requirement from the binary. This check reads the glibc symbol versions the binary
references (`objdump -T`) and exits non-zero if any is newer than X.Y, so a toolchain,
dependency or build-image change cannot silently raise the requirement.

    python3 scripts/check_glibc.py target/release/taskvoice [--cargo-toml Cargo.toml]
"""

from __future__ import annotations

import argparse
import re
import subprocess
import sys
import tomllib
from pathlib import Path

LIBC6_RE = re.compile(r"\blibc6\s*\(\s*>=\s*([0-9]+(?:\.[0-9]+)+)\s*\)")
GLIBC_RE = re.compile(r"\bGLIBC_([0-9]+(?:\.[0-9]+)+)\b")


def version_key(version: str) -> tuple[int, ...]:
    return tuple(int(part) for part in version.split("."))


def declared_minimum(cargo_toml: Path) -> str:
    """The X.Y of `libc6 (>= X.Y)` in the .deb's `depends`."""
    with cargo_toml.open("rb") as f:
        depends = tomllib.load(f)["package"]["metadata"]["deb"]["depends"]
    match = LIBC6_RE.search(depends)
    if match is None:
        raise ValueError(f"{cargo_toml}: no `libc6 (>= X.Y)` in [package.metadata.deb].depends")
    return match.group(1)


def required_versions(binary: Path) -> list[str]:
    """Every GLIBC_x.y version the binary's dynamic symbols reference, oldest first."""
    dump = subprocess.run(
        ["objdump", "-T", str(binary)], check=True, capture_output=True, text=True
    ).stdout
    return sorted(set(GLIBC_RE.findall(dump)), key=version_key)


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("binary", type=Path, help="Linux ELF binary to check")
    parser.add_argument("--cargo-toml", type=Path, default=Path("Cargo.toml"))
    args = parser.parse_args(argv)

    declared = declared_minimum(args.cargo_toml)
    versions = required_versions(args.binary)
    if not versions:
        print(f"::error::{args.binary}: no GLIBC symbol versions found; is it a glibc ELF binary?")
        return 1
    newest = versions[-1]
    too_new = [v for v in versions if version_key(v) > version_key(declared)]
    if too_new:
        print(
            f"::error::{args.binary} needs glibc {newest}, but the .deb declares "
            f"libc6 (>= {declared}). Build in the old-glibc image "
            "(scripts/build-linux-release.sh) or, if raising the minimum is intended, "
            "update Cargo.toml and the documented minimum."
        )
        print(f"Versions newer than {declared}: {', '.join(too_new)}")
        return 1
    print(f"{args.binary} needs glibc {newest}; the .deb declares libc6 (>= {declared}).")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
