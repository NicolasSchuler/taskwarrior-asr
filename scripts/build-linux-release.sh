#!/usr/bin/env bash
# Build target/release/taskvoice inside an old-glibc container, so the Linux tarballs, .deb and
# .rpm also run on older distributions. The release workflow runs it from the repository root:
#
#   docker run --rm -v "$PWD:/src" -w /src -e HOST_UID="$(id -u)" -e HOST_GID="$(id -g)" \
#     IMAGE bash scripts/build-linux-release.sh
#
# IMAGE is an AlmaLinux 8 (glibc 2.28) image; ALSA comes from its AppStream repository.
# `scripts/check_glibc.py` then fails the release if the binary needs a newer glibc than the
# `.deb` declares. HOST_UID/HOST_GID give `target/` back to the runner's user afterwards.
set -euo pipefail

dnf -y -q install gcc gcc-c++ make cmake alsa-lib-devel pkgconf-pkg-config >/dev/null

if ! command -v cargo >/dev/null 2>&1; then
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
    | sh -s -- -y -q --profile minimal --default-toolchain "${RUST_TOOLCHAIN:-stable}"
  # shellcheck source=/dev/null
  . "${CARGO_HOME:-$HOME/.cargo}/env"
fi

ldd --version | head -n 1
rustc --version
cargo build --release --locked

if [[ -n "${HOST_UID:-}" ]]; then
  chown -R "${HOST_UID}:${HOST_GID:-${HOST_UID}}" target
fi
