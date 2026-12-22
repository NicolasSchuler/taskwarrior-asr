#!/usr/bin/env bash
# Build the standalone site and check local links in both reading formats.
set -euo pipefail
cd "$(dirname "$0")/.."

check_links() {
    lychee --offline --include-fragments --no-progress "$@"
}

# Read the guide as Markdown. Lychee treats .txt as plain text by default.
check_guide() {
    check_links --base-url "file://$PWD/" --default-extension md - < "$1"
}

check_links README.md CONTRIBUTING.md CHANGELOG.md AGENTS.md .agents/reviews docs "$@"
check_guide llms.txt
check_guide llm.txt

mdbook build
site=target/book/html
mkdir -p "$site/docs"
cp target/book/markdown/*.md "$site/docs/"
cp llms.txt "$site/llms.txt"

check_links --root-dir "$PWD/$site" "$site"/*.html "$site/docs"
cd "$site"
check_guide llms.txt
