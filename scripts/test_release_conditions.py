"""Check the job conditions of .github/workflows/release.yml without running the workflow.

The release must never publish unsigned macOS archives while signing is switched on, must
never expose the signing certificate outside a tag run, and must not silently skip Homebrew
or crates.io when signing is off. This script reads each job's `needs` and `if`, evaluates
the conditions the way GitHub Actions does for every combination of trigger, switch and job
outcome, and checks those rules.

Modelled GitHub semantics (docs: "Expressions" and "Workflow syntax", jobs.<job_id>.needs):
- An `if` without a status function gets an implicit `success()`.
- At job level, `success()` is false once any ancestor job (through `needs`, transitively)
  failed, was skipped or was cancelled: "a failure or skip applies to all jobs in the
  dependency chain from the point of failure or skip onwards".
- String comparison is case-insensitive; a missing variable is null and equals nothing.

    python3 scripts/test_release_conditions.py [WORKFLOW]
"""

from __future__ import annotations

import itertools
import re
import sys
from dataclasses import dataclass, field
from pathlib import Path

WORKFLOW = Path(__file__).resolve().parent.parent / ".github" / "workflows" / "release.yml"
STATUS_FUNCTIONS = ("success", "failure", "cancelled", "always")


# --- Reading the workflow ------------------------------------------------------------------


@dataclass
class Job:
    name: str
    needs: list[str] = field(default_factory=list)
    condition: str | None = None
    step_conditions: dict[str, str] = field(default_factory=dict)


def read_scalar(lines: list[str], i: int, key_indent: int) -> tuple[str, int]:
    """The value of the `key: value` on line i, following `>-` and `|` block scalars."""
    value = lines[i].split(":", 1)[1].strip()
    i += 1
    if value in (">-", ">", "|", "|-"):
        parts = []
        while i < len(lines) and (not lines[i].strip() or indent(lines[i]) > key_indent):
            parts.append(lines[i].strip())
            i += 1
        value = " ".join(p for p in parts if p)
    return value, i


def indent(line: str) -> int:
    return len(line) - len(line.lstrip(" "))


def parse_jobs(text: str) -> dict[str, Job]:
    lines = text.splitlines()
    start = lines.index("jobs:") + 1
    jobs: dict[str, Job] = {}
    job: Job | None = None
    step_name: str | None = None
    i = start
    while i < len(lines):
        line = lines[i]
        stripped = line.strip()
        if not stripped or stripped.startswith("#"):
            i += 1
            continue
        level = indent(line)
        if level == 0:
            break
        if level == 2 and stripped.endswith(":"):
            job = Job(stripped[:-1])
            jobs[job.name] = job
            step_name = None
            i += 1
            continue
        assert job is not None
        if level == 4 and stripped.startswith("needs:"):
            value, i = read_scalar(lines, i, 4)
            job.needs = [n.strip() for n in value.strip("[]").split(",") if n.strip()]
            continue
        if level == 4 and stripped.startswith("if:"):
            job.condition, i = read_scalar(lines, i, 4)
            continue
        if level == 6 and stripped.startswith("- name:"):
            step_name = stripped.split(":", 1)[1].strip()
        elif level == 6 and stripped.startswith("- "):
            step_name = None
        if level == 8 and stripped.startswith("if:") and step_name and job.name == "release":
            job.step_conditions[step_name], i = read_scalar(lines, i, 8)
            continue
        i += 1
    return jobs


# --- Evaluating expressions ----------------------------------------------------------------

TOKEN_RE = re.compile(
    r"\s*(?:(?P<str>'(?:[^']|'')*')|(?P<op>==|!=|&&|\|\||!|\(|\)|,)|(?P<word>[A-Za-z_][\w.\-]*))"
)


class Expr:
    def __init__(self, source: str, lookup, functions):
        source = source.strip()
        if source.startswith("${{") and source.endswith("}}"):
            source = source[3:-2]
        self.tokens = self.tokenize(source)
        self.pos = 0
        self.lookup = lookup
        self.functions = functions

    @staticmethod
    def tokenize(source: str) -> list[tuple[str, str]]:
        tokens, pos = [], 0
        while pos < len(source):
            if source[pos:].strip() == "":
                break
            match = TOKEN_RE.match(source, pos)
            if not match:
                raise ValueError(f"cannot parse {source[pos:]!r}")
            kind = match.lastgroup
            tokens.append((kind, match.group(kind)))
            pos = match.end()
        return tokens

    def peek(self) -> str | None:
        return self.tokens[self.pos][1] if self.pos < len(self.tokens) else None

    def take(self, expected: str | None = None) -> tuple[str, str]:
        token = self.tokens[self.pos]
        if expected is not None and token[1] != expected:
            raise ValueError(f"expected {expected!r}, got {token[1]!r}")
        self.pos += 1
        return token

    def evaluate(self):
        value = self.parse_or()
        if self.pos != len(self.tokens):
            raise ValueError(f"trailing tokens {self.tokens[self.pos:]}")
        return value

    def parse_or(self):
        value = self.parse_and()
        while self.peek() == "||":
            self.take()
            right = self.parse_and()
            value = value if truthy(value) else right
        return value

    def parse_and(self):
        value = self.parse_not()
        while self.peek() == "&&":
            self.take()
            right = self.parse_not()
            value = right if truthy(value) else value
        return value

    def parse_not(self):
        if self.peek() == "!":
            self.take()
            return not truthy(self.parse_not())
        return self.parse_comparison()

    def parse_comparison(self):
        left = self.parse_primary()
        if self.peek() in ("==", "!="):
            op = self.take()[1]
            right = self.parse_primary()
            equal = loose_equal(left, right)
            return equal if op == "==" else not equal
        return left

    def parse_primary(self):
        kind, text = self.take()
        if text == "(":
            value = self.parse_or()
            self.take(")")
            return value
        if kind == "str":
            return text[1:-1].replace("''", "'")
        if self.peek() == "(":
            self.take("(")
            args = []
            while self.peek() != ")":
                args.append(self.parse_or())
                if self.peek() == ",":
                    self.take(",")
            self.take(")")
            return self.functions[text](*args)
        if text in ("true", "false"):
            return text == "true"
        return self.lookup(text)


def truthy(value) -> bool:
    return value not in (None, False, "", 0)


def loose_equal(a, b) -> bool:
    if isinstance(a, str) and isinstance(b, str):
        return a.lower() == b.lower()
    return a == b


# --- Simulating one run --------------------------------------------------------------------


@dataclass(frozen=True)
class Run:
    ref: str
    signing: str | None  # vars.MACOS_SIGNING
    prerelease: bool
    failing: frozenset[str]  # jobs that fail if they run
    cancelled_during: str | None = None  # the workflow is cancelled while this job runs


def ancestors(jobs: dict[str, Job], name: str) -> set[str]:
    found: set[str] = set()
    stack = list(jobs[name].needs)
    while stack:
        need = stack.pop()
        if need not in found:
            found.add(need)
            stack.extend(jobs[need].needs)
    return found


def order(jobs: dict[str, Job]) -> list[str]:
    done: list[str] = []
    while len(done) < len(jobs):
        for name, job in jobs.items():
            if name not in done and all(n in done for n in job.needs):
                done.append(name)
    return done


def simulate(jobs: dict[str, Job], run: Run) -> tuple[dict[str, str], dict[str, bool]]:
    results: dict[str, str] = {}
    cancelled = False
    steps_run: dict[str, bool] = {}
    for name in order(jobs):
        job = jobs[name]
        ups = ancestors(jobs, name)

        def lookup(path: str, job=job):
            parts = path.split(".")
            if parts[0] == "github" and parts[1] == "ref":
                return run.ref
            if parts[0] == "vars":
                return run.signing if parts[1] == "MACOS_SIGNING" else None
            if parts[0] == "needs":
                assert parts[1] in job.needs, f"{job.name} reads needs.{parts[1]} without needing it"
                if parts[2] == "result":
                    return results[parts[1]]
                if parts[2:] == ["outputs", "prerelease"]:
                    if results[parts[1]] != "success":
                        return None
                    return "true" if run.prerelease else "false"
            raise KeyError(path)

        functions = {
            "startsWith": lambda a, b: str(a or "").lower().startswith(str(b or "").lower()),
            "success": lambda: all(results[u] == "success" for u in ups),
            "failure": lambda: any(results[u] == "failure" for u in ups),
            "cancelled": lambda: cancelled,
            "always": lambda: True,
        }
        condition = job.condition or "success()"
        if not any(re.search(rf"\b{f}\(", condition) for f in STATUS_FUNCTIONS):
            condition = f"success() && ({condition.strip().removeprefix('${{').removesuffix('}}')})"
        runs = truthy(Expr(condition, lookup, functions).evaluate())
        if not runs:
            results[name] = "skipped"
        elif run.cancelled_during == name:
            results[name] = "cancelled"
        else:
            results[name] = "failure" if name in run.failing else "success"
            for step, step_condition in job.step_conditions.items():
                steps_run[step] = truthy(Expr(step_condition, lookup, functions).evaluate())
        if run.cancelled_during == name:
            cancelled = True
    return results, steps_run


# --- The rules -----------------------------------------------------------------------------

TAG = "refs/tags/v1.2.3"
BRANCH = "refs/heads/some-branch"
SIGNED = "Download signed macOS archives"
UNSIGNED = "Download unsigned macOS archives"


def check(jobs: dict[str, Job]) -> list[str]:
    problems: list[str] = []
    names = list(jobs)
    for ref, signing, prerelease, cancelled_during in itertools.product(
        (TAG, BRANCH), (None, "false", "true"), (False, True), (None, *names)
    ):
        for count in range(len(names) + 1):
            for failing in itertools.combinations(names, count):
                run = Run(ref, signing, prerelease, frozenset(failing), cancelled_during)
                results, steps = simulate(jobs, run)
                ok = lambda job: results[job] == "success"  # noqa: E731
                ran = lambda job: results[job] != "skipped"  # noqa: E731
                on = signing == "true"

                def fail(message: str) -> None:
                    problems.append(f"{message}: {run} -> {results} {steps}")

                if ran("macos-sign") and not (ref == TAG and on):
                    fail("signing certificate reachable outside a switched-on tag run")
                if ran("release"):
                    if ref != TAG or not ok("verify") or not ok("build"):
                        fail("release ran without a tag and passing verify and build")
                    if on and not ok("macos-sign"):
                        fail("release ran although signing is on and did not succeed")
                if results["release"] in ("success", "failure"):
                    if steps.get(SIGNED) == steps.get(UNSIGNED):
                        fail("release must download exactly one set of macOS archives")
                    if steps.get(SIGNED) != on:
                        fail("release downloads the wrong macOS archives")
                for job in ("homebrew", "crates-io"):
                    if ran(job) and (not ok("release") or prerelease):
                        fail(f"{job} ran without a successful stable release")
                    healthy = not failing and cancelled_during is None
                    if ref == TAG and not prerelease and healthy and not ran(job):
                        fail(f"{job} was skipped in a successful stable release")
                if ref == TAG and not failing and cancelled_during is None and not ran("release"):
                    fail("release was skipped although everything succeeded")
                if cancelled_during is not None:
                    later = names[names.index(cancelled_during) + 1 :]
                    for job in later:
                        if job in ("macos-sign", "release", "homebrew", "crates-io") and ran(job):
                            fail(f"{job} ran after the workflow was cancelled")
    return problems


def model_sanity() -> list[str]:
    """The implicit success() must skip a job whose ancestor was skipped; otherwise the model
    could not have caught the bug the explicit conditions avoid."""
    jobs = {
        "a": Job("a", condition="${{ false }}"),
        "b": Job("b", needs=["a"], condition="${{ !cancelled() }}"),
        "c": Job("c", needs=["b"], condition="${{ true }}"),
    }
    results, _ = simulate(jobs, Run(TAG, None, False, frozenset()))
    expected = {"a": "skipped", "b": "success", "c": "skipped"}
    return [] if results == expected else [f"model sanity: {results} != {expected}"]


def main(argv: list[str]) -> int:
    workflow = Path(argv[0]) if argv else WORKFLOW
    jobs = parse_jobs(workflow.read_text(encoding="utf-8"))
    expected = {"verify", "build", "macos-sign", "release", "homebrew", "crates-io"}
    if set(jobs) != expected:
        print(f"unexpected jobs {sorted(jobs)}; update this check")
        return 1
    if set(jobs["release"].step_conditions) != {SIGNED, UNSIGNED}:
        print(f"release step conditions changed: {sorted(jobs['release'].step_conditions)}")
        return 1
    problems = model_sanity() + check(jobs)
    for problem in problems[:20]:
        print(problem)
    if problems:
        print(f"{len(problems)} problem(s)")
        return 1
    print("release.yml job conditions hold for every combination checked")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
