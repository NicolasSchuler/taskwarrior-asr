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

# Pinned rustup-init release and SHA-256 digests from https://static.rust-lang.org/rustup/archive/.
RUSTUP_VERSION="1.29.4"

rustup_dir=""
cleanup() {
  if [[ -n "${rustup_dir}" ]]; then
    rm -rf "${rustup_dir}"
  fi
  if [[ -n "${HOST_UID:-}" && -d target ]]; then
    chown -R "${HOST_UID}:${HOST_GID:-${HOST_UID}}" target
  fi
}
trap cleanup EXIT

dnf -y -q install gcc gcc-c++ make cmake alsa-lib-devel pkgconf-pkg-config >/dev/null

if ! command -v cargo >/dev/null 2>&1; then
  arch="$(uname -m)"
  case "${arch}" in
    x86_64)
      rustup_target="x86_64-unknown-linux-gnu"
      rustup_sha256="dd881cd289f588cae10e098b675fe77e2dc66cba7246a2ef2381f33a0f363c13"
      ;;
    aarch64)
      rustup_target="aarch64-unknown-linux-gnu"
      rustup_sha256="62688ed6e38d7331725d3d7d6029811188350be85d74f07f6edf22929a8a9125"
      ;;
    *)
      echo "unsupported Linux build architecture: ${arch}" >&2
      exit 1
      ;;
  esac
  # rustup-init inspects argv[0]'s basename and enters proxy mode unless it is named `rustup-init`.
  rustup_dir="$(mktemp -d)"
  rustup_init="${rustup_dir}/rustup-init"
  curl --proto '=https' --tlsv1.2 -sSf \
    "https://static.rust-lang.org/rustup/archive/${RUSTUP_VERSION}/${rustup_target}/rustup-init" \
    -o "${rustup_init}"
  echo "${rustup_sha256}  ${rustup_init}" | sha256sum -c -
  chmod +x "${rustup_init}"
  "${rustup_init}" -y -q --profile minimal --default-toolchain "${RUST_TOOLCHAIN:-stable}"
  rm -rf "${rustup_dir}"
  rustup_dir=""
  # shellcheck source=/dev/null
  . "${CARGO_HOME:-$HOME/.cargo}/env"
fi

# Avoid `ldd --version | head -n 1`: under `set -o pipefail`, `head` closing the pipe early can
# kill `ldd` with SIGPIPE (exit code 141).
ldd_version="$(ldd --version)"
printf '%s\n' "${ldd_version%%$'\n'*}"
rustc --version
cargo build --release --locked
