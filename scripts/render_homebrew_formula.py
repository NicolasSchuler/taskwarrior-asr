"""Render Formula/taskvoice.rb for NicolasSchuler/homebrew-tap from release SHA256SUMS."""

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path

REPO_URL = "https://github.com/NicolasSchuler/taskwarrior-asr"
# The guides published by .github/workflows/pages.yml (`brew home taskvoice` opens it).
DOCS_URL = "https://nicolasschuler.github.io/taskwarrior-asr/"
TARGETS = (
    "aarch64-apple-darwin",
    "x86_64-apple-darwin",
    "aarch64-unknown-linux-gnu",
    "x86_64-unknown-linux-gnu",
)
SHA256_RE = re.compile(r"^[0-9a-f]{64}$")
VERSION_RE = re.compile(r"^[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?$")


def parse_checksums(path: Path) -> dict[str, str]:
    checksums: dict[str, str] = {}
    for line_no, raw in enumerate(path.read_text(encoding="utf-8").splitlines(), start=1):
        line = raw.strip()
        if not line:
            continue
        parts = line.split(None, 1)
        if len(parts) != 2:
            raise ValueError(f"{path}:{line_no}: malformed checksum line")
        digest, filename = parts[0].lower(), parts[1].lstrip("*").strip()
        if not SHA256_RE.match(digest):
            raise ValueError(f"{path}:{line_no}: invalid sha256 digest {digest!r}")
        checksums[Path(filename).name] = digest
    return checksums


def render_formula(version: str, checksums: dict[str, str]) -> str:
    if not VERSION_RE.match(version):
        raise ValueError(f"invalid release version {version!r}")

    def archive_name(target: str) -> str:
        return f"taskvoice-v{version}-{target}.tar.gz"

    def archive_url(target: str) -> str:
        return f"{REPO_URL}/releases/download/v{version}/{archive_name(target)}"

    missing = [archive_name(target) for target in TARGETS if archive_name(target) not in checksums]
    if missing:
        raise ValueError("missing checksums for: " + ", ".join(missing))

    def sha_for(target: str) -> str:
        return checksums[archive_name(target)]

    # Omit an explicit `version` line: Homebrew infers it from the archive URLs, and
    # `brew audit --strict` rejects a redundant `version` in the tap.
    return f'''class Taskvoice < Formula
  desc "Voice and text task capture for Taskwarrior, scoped to your Git repo"
  homepage "{DOCS_URL}"
  license "MIT"

  livecheck do
    url :stable
    strategy :github_latest
  end

  depends_on "task"

  on_macos do
    on_arm do
      url "{archive_url("aarch64-apple-darwin")}"
      sha256 "{sha_for("aarch64-apple-darwin")}"
    end

    on_intel do
      url "{archive_url("x86_64-apple-darwin")}"
      sha256 "{sha_for("x86_64-apple-darwin")}"
    end
  end

  on_linux do
    on_arm do
      url "{archive_url("aarch64-unknown-linux-gnu")}"
      sha256 "{sha_for("aarch64-unknown-linux-gnu")}"
    end

    on_intel do
      url "{archive_url("x86_64-unknown-linux-gnu")}"
      sha256 "{sha_for("x86_64-unknown-linux-gnu")}"
    end

    depends_on "alsa-lib"
  end

  def install
    bin.install "taskvoice"
    bash_completion.install "completions/taskvoice.bash" => "taskvoice"
    zsh_completion.install "completions/_taskvoice"
    fish_completion.install "completions/taskvoice.fish"
    man1.install Dir["man/man1/*.1"]
    pkgshare.install "config.example.toml"
  end

  test do
    assert_match version.to_s, shell_output("#{{bin}}/taskvoice --version")
    assert_match "_taskvoice", shell_output("#{{bin}}/taskvoice completions zsh")
  end
end
'''


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--version", required=True, help="Release version without leading v (e.g. 0.1.0)")
    parser.add_argument("--checksums", required=True, type=Path, help="Path to SHA256SUMS")
    parser.add_argument("--output", type=Path, help="Write formula to this path instead of stdout")
    args = parser.parse_args(argv)

    version = args.version.removeprefix("v")
    formula = render_formula(version, parse_checksums(args.checksums))
    if args.output is not None:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(formula, encoding="utf-8")
    else:
        sys.stdout.write(formula)
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
