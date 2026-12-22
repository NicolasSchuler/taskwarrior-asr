"""Adapt repository links to the HTML site and its docs/ Markdown mirror."""

import json
import sys


def rewrite_links(items: list[dict], repository: str, prefix: str) -> None:
    for item in items:
        if chapter := item.get("Chapter"):
            # All chapters live directly under docs/. mdBook names its README index.
            chapter["content"] = (
                chapter["content"]
                .replace("](README.md", "](index.md")
                .replace("](../", f"]({repository}/")
                .replace(f"]({repository}/llms.txt)", f"]({prefix}llms.txt)")
                .replace("](assets/", f"]({prefix}assets/")
            )
            rewrite_links(chapter["sub_items"], repository, prefix)


if __name__ == "__main__":
    if sys.argv[1:2] == ["supports"]:
        sys.exit(0 if sys.argv[2] in {"html", "markdown"} else 1)
    context, book = json.load(sys.stdin)
    root = "../" if context["renderer"] == "markdown" else ""
    url = context["config"]["output"]["html"]["git-repository-url"]
    rewrite_links(book["items"], f"{url}/blob/master", root)
    json.dump(book, sys.stdout)
