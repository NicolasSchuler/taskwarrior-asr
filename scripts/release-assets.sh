#!/usr/bin/env bash
# Generate the shell completions and man pages that release packages ship next to the binary,
# from the binary itself (`taskvoice completions`, `taskvoice man`), so they always match its
# flags. BINARY must run on this machine; the files are the same for every platform.
#
#   bash scripts/release-assets.sh BINARY OUT_DIR
#
# Writes OUT_DIR/completions/{taskvoice.bash,_taskvoice,taskvoice.fish,taskvoice.elv,_taskvoice.ps1}
# and OUT_DIR/man/man1/*.1. The release workflow uses OUT_DIR=target/assets, which the `.deb`
# and `.rpm` asset lists in Cargo.toml and the tarball layout (and so the Homebrew formula)
# expect.
set -euo pipefail

if [[ $# -ne 2 ]]; then
  echo "usage: $0 BINARY OUT_DIR" >&2
  exit 2
fi
bin="$1"
out="$2"

rm -rf "${out}"
mkdir -p "${out}/completions"
"${bin}" completions bash > "${out}/completions/taskvoice.bash"
"${bin}" completions zsh > "${out}/completions/_taskvoice"
"${bin}" completions fish > "${out}/completions/taskvoice.fish"
"${bin}" completions elvish > "${out}/completions/taskvoice.elv"
"${bin}" completions powershell > "${out}/completions/_taskvoice.ps1"
"${bin}" man --dir "${out}/man/man1"

for file in "${out}"/completions/* ; do
  if [[ ! -s "${file}" ]]; then
    echo "error: ${file} is empty" >&2
    exit 1
  fi
done
if [[ ! -s "${out}/man/man1/taskvoice.1" ]]; then
  echo "error: ${out}/man/man1/taskvoice.1 is missing" >&2
  exit 1
fi
