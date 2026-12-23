"""Regression tests for the release helper scripts without Docker or network access.

Checks:
- scripts/build-linux-release.sh downloads rustup-init under the basename `rustup-init`
  (rustup-init inspects argv[0] and enters proxy mode otherwise), verifies its pinned
  SHA-256 for both x86_64 and aarch64, passes RUST_TOOLCHAIN, runs `cargo build --release
  --locked`, and cleans up its temporary directory on both success and failure.
- scripts/render_homebrew_formula.py omits a redundant top-level `version` line (Homebrew
  infers it from the archive URLs and `brew audit --strict` rejects an explicit one) and
  renders valid Ruby with all four platform archives.

    python3 scripts/test_release_scripts.py
"""

from __future__ import annotations

import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parent
BUILD_LINUX = SCRIPTS / "build-linux-release.sh"
RENDER_HOMEBREW = SCRIPTS / "render_homebrew_formula.py"

REQUIRED_TOOLS = ("bash", "basename", "cat", "chmod", "head", "mkdir", "mktemp", "rm")
TARGETS = (
    "aarch64-apple-darwin",
    "x86_64-apple-darwin",
    "aarch64-unknown-linux-gnu",
    "x86_64-unknown-linux-gnu",
)


def make_stub(path: Path, body: str) -> None:
    path.write_text("#!/usr/bin/env bash\nset -euo pipefail\n" + body, encoding="utf-8")
    path.chmod(0o755)


def make_hermetic_bin(fake_bin: Path) -> None:
    fake_bin.mkdir()
    for tool in REQUIRED_TOOLS:
        resolved = shutil.which(tool)
        assert resolved is not None, f"required tool missing from PATH: {tool}"
        (fake_bin / tool).symlink_to(resolved)


def pinned_sha256(arch: str) -> tuple[str, str, str]:
    text = BUILD_LINUX.read_text(encoding="utf-8")
    version_match = re.search(r'^RUSTUP_VERSION="([^"]+)"', text, re.MULTILINE)
    assert version_match is not None, (
        "RUSTUP_VERSION missing from build-linux-release.sh"
    )
    block_match = re.search(
        rf"{re.escape(arch)}\)\s+rustup_target=\"([^\"]+)\"\s+rustup_sha256=\"([0-9a-f]{{64}})\"",
        text,
    )
    assert block_match is not None, f"missing target/sha256 block for {arch}"
    return version_match.group(1), block_match.group(1), block_match.group(2)


def test_build_linux_release_success() -> None:
    bash = shutil.which("bash")
    assert bash is not None, "bash not found"
    for arch in ("x86_64", "aarch64"):
        rustup_version, expected_target, expected_sha = pinned_sha256(arch)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            fake_bin = root / "bin"
            fake_home = root / "home"
            fake_tmp = root / "tmp"
            log_file = root / "log.txt"
            make_hermetic_bin(fake_bin)
            fake_home.mkdir()
            fake_tmp.mkdir()

            make_stub(fake_bin / "dnf", 'echo "dnf $*" >> "$TEST_LOG"\n')
            make_stub(fake_bin / "uname", f'echo "{arch}"\n')
            # Emit >64 KiB across multiple lines so piping to `head -n 1` under `set -o pipefail`
            # would deterministically fail with SIGPIPE (exit 141).
            make_stub(
                fake_bin / "ldd",
                'printf "ldd (GNU libc) 2.28\\n"\n'
                "for ((i = 0; i < 2000; i++)); do\n"
                '  printf "Copyright (C) Free Software Foundation, Inc. padding-line-for-pipe-buffer\\n"\n'
                "done\n",
            )
            make_stub(
                fake_bin / "curl",
                """
echo "curl $*" >> "$TEST_LOG"
out=""
while [[ $# -gt 0 ]]; do
  if [[ "$1" == "-o" ]]; then
    out="$2"
    shift 2
  else
    shift
  fi
done
cat <<'EOF' > "$out"
#!/usr/bin/env bash
set -euo pipefail
base="$(basename "$0")"
if [[ "$base" != "rustup-init" ]]; then
  echo "error: unknown proxy name: '${base%%.*}'" >&2
  exit 1
fi
echo "rustup-init argv0=$0 args=$*" >> "$TEST_LOG"
mkdir -p "$HOME/.cargo/bin"
cat <<'ENV' > "$HOME/.cargo/env"
export PATH="$HOME/.cargo/bin:$PATH"
ENV
cat <<'CARGO' > "$HOME/.cargo/bin/cargo"
#!/usr/bin/env bash
echo "cargo $*" >> "$TEST_LOG"
CARGO
cat <<'RUSTC' > "$HOME/.cargo/bin/rustc"
#!/usr/bin/env bash
echo "rustc 1.100.1 (stub)"
RUSTC
chmod +x "$HOME/.cargo/bin/cargo" "$HOME/.cargo/bin/rustc"
EOF
""",
            )
            make_stub(
                fake_bin / "sha256sum",
                f"""
read -r digest path
echo "sha256sum digest=$digest path=$path" >> "$TEST_LOG"
[[ "$digest" == "{expected_sha}" ]] || {{ echo "unexpected sha256: $digest" >&2; exit 1; }}
[[ "$(basename "$path")" == "rustup-init" ]] || {{ echo "unexpected basename: $path" >&2; exit 1; }}
""",
            )

            env = {
                "PATH": str(fake_bin),
                "HOME": str(fake_home),
                "TMPDIR": str(fake_tmp),
                "TEST_LOG": str(log_file),
                "RUST_TOOLCHAIN": "1.100.1",
            }
            res = subprocess.run(
                [bash, str(BUILD_LINUX)],
                check=False,
                env=env,
                capture_output=True,
                text=True,
            )
            assert res.returncode == 0, (
                f"{arch} failed:\nstdout={res.stdout}\nstderr={res.stderr}"
            )

            log = log_file.read_text(encoding="utf-8")
            expected_url = (
                f"https://static.rust-lang.org/rustup/archive/"
                f"{rustup_version}/{expected_target}/rustup-init"
            )
            assert expected_url in log, log
            assert (
                "/rustup-init args=-y -q --profile minimal --default-toolchain 1.100.1"
                in log
            ), log
            assert "cargo build --release --locked" in log, log
            assert "ldd (GNU libc) 2.28" in res.stdout, res.stdout
            assert "padding-line-for-pipe-buffer" not in res.stdout, res.stdout
            assert list(fake_tmp.iterdir()) == [], (
                f"temp dir leaked: {list(fake_tmp.iterdir())}"
            )


def test_build_linux_release_cleans_up_on_checksum_failure() -> None:
    bash = shutil.which("bash")
    assert bash is not None, "bash not found"
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        fake_bin = root / "bin"
        fake_home = root / "home"
        fake_tmp = root / "tmp"
        make_hermetic_bin(fake_bin)
        fake_home.mkdir()
        fake_tmp.mkdir()

        make_stub(fake_bin / "dnf", ":\n")
        make_stub(fake_bin / "uname", 'echo "x86_64"\n')
        make_stub(
            fake_bin / "curl",
            """
out=""
while [[ $# -gt 0 ]]; do
  if [[ "$1" == "-o" ]]; then out="$2"; shift 2; else shift; fi
done
printf 'bad-binary' > "$out"
""",
        )
        make_stub(fake_bin / "sha256sum", 'echo "checksum mismatch" >&2; exit 1\n')

        env = {
            "PATH": str(fake_bin),
            "HOME": str(fake_home),
            "TMPDIR": str(fake_tmp),
        }
        res = subprocess.run(
            [bash, str(BUILD_LINUX)],
            check=False,
            env=env,
            capture_output=True,
            text=True,
        )
        assert res.returncode != 0, "expected checksum failure to abort build"
        assert list(fake_tmp.iterdir()) == [], (
            f"temp dir leaked on error: {list(fake_tmp.iterdir())}"
        )


def test_render_homebrew_formula() -> None:
    version = "0.2.0"
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        checksums = root / "SHA256SUMS"
        formula_path = root / "taskvoice.rb"
        lines = [
            f"{str(i) * 64}  taskvoice-v{version}-{target}.tar.gz"
            for i, target in enumerate(TARGETS, start=1)
        ]
        checksums.write_text("\n".join(lines) + "\n", encoding="utf-8")

        subprocess.run(
            [
                sys.executable,
                "-B",
                str(RENDER_HOMEBREW),
                "--version",
                version,
                "--checksums",
                str(checksums),
                "--output",
                str(formula_path),
            ],
            check=True,
        )
        rendered = formula_path.read_text(encoding="utf-8")
        assert not re.search(r"^\s*version\s+\"", rendered, re.MULTILINE), (
            "explicit `version` fails `brew audit --strict` when inferred from the URL:\n"
            + rendered
        )
        for i, target in enumerate(TARGETS, start=1):
            assert f"taskvoice-v{version}-{target}.tar.gz" in rendered
            assert f'sha256 "{str(i) * 64}"' in rendered

        ruby = shutil.which("ruby")
        if ruby is not None:
            subprocess.run(
                [ruby, "-c", str(formula_path)], check=True, capture_output=True
            )


def main() -> int:
    test_build_linux_release_success()
    test_build_linux_release_cleans_up_on_checksum_failure()
    test_render_homebrew_formula()
    print("release helper script checks passed")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
