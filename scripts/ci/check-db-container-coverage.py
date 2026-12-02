#!/usr/bin/env python3
"""Fail when a `database-container-tests` test target is not run by required Rust CI.

The real-database tests (PostgreSQL and MySQL through `aster_forge_test` containers) sit behind
the test-only `database-container-tests` feature, which no default build enables. A target that
needs it runs only when a workflow step names the package, enables every feature the target
needs and selects the target, so a new target can silently fall out of CI. This script finds
every such target and every `cargo test` step that `Required Rust CI` depends on, and fails
unless each target is run by at least one of those steps.

A target needs the feature when
- its `required-features` (cargo metadata) contain `database-container-tests`, or
- its module tree has a `cfg` on `feature = "database-container-tests"` (for example
  `#[cfg(feature = "database-container-tests")]` tests inside an ordinary target).
The features it needs are its `required-features`, `database-container-tests`, the features of
its crate-level `#![cfg(...)]` and of every cfg that gates container tests (with the cfgs of the
`mod` declarations reaching them and of cfg-gated inline modules in the same file). Only
`feature = "..."` predicates combined with `all(...)`, and platform predicates evaluated for the
Linux runner, can be decided; `any`/`not` over features, unknown predicates (`debug_assertions`
depends on the profile), gates that are never true on Linux and gated tests that are also
`#[ignore]`d are errors. Rust string, char and comment contents never count as syntax.

A step counts when it is reached from the `ci-gate` job of rust.yml (directly, or through local
reusable workflows called by a job the gate needs) and always runs with its job: the step has
no `if:`, and neither it nor its job has `continue-on-error` or a `working-directory` other
than the root. Every job on the way, and every job it `needs`, has no `if:` either; the only
exception is a rust.yml job whose `if` is exactly the container-suite selection
(`needs.changes.outputs.has_db_containers == 'true'`), which check-results.py requires to
succeed whenever a crate declaring the feature is affected. In its `run` script, a
`cargo [+toolchain] test` command covers a target when it
- selects the package with `-p`/`--package` or `--workspace` (without `--exclude`ing it),
- enables every needed feature (`--features`, `pkg/feature`, defaults, `--all-features`, and the
  features those enable),
- selects the target as cargo does: no target flags or `--tests` (both only for targets whose
  `test` flag is set), `--all-targets`, `--test <name or glob>`, `--lib` for a library, or
  `--bins`/`--bin <name or glob>` for a binary (other target kinds with container tests are an
  error),
- runs every test: no `--no-run`, test-name filter, `--skip`, `--exact`, `--ignored` or `--list`,
- is reached unconditionally in the checkout root: nothing before it in the script changes
  directory, exits, branches, loops, defines a function, opens a subshell or a heredoc, turns
  off `errexit` or cannot be parsed, it does not run after `&&` or `||` (also across lines),
  and the step uses the default shell or `shell: bash`, and
- keeps its exit status: not piped, backgrounded or followed by `&&`/`||` (the default `bash -e`
  shell has no pipefail and ignores failures inside command lists).
Values the script cannot resolve (`$VAR`, `${{ ... }}`) never count. An option the script does
not know is an error rather than a guess, so coverage stays provable.

    check-db-container-coverage.py            check this repository
    check-db-container-coverage.py --root D   check the workspace and workflows under D

Exit status: 0 covered, 1 a target is not covered, 2 malformed input (manifest, workflow,
shell syntax, unknown cargo option or unsupported source construct).

Workflows are read with a small YAML reader that accepts the block subset the workflows use
and rejects anchors, aliases, tags, flow mappings and multi-line quoted scalars, so the check
needs no third-party package.
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass, field
import fnmatch
import json
from pathlib import Path
import re
import shlex
import subprocess
import sys


ROOT = Path(__file__).resolve().parents[2]
FEATURE = "database-container-tests"
ENTRY_WORKFLOW = "rust.yml"
GATE_JOB = "ci-gate"
# The `if` of the rust.yml job that runs the container tests; check-results.py requires the
# job to succeed whenever `changes` selects it.
SELECTION = "needs.changes.outputs.has_db_containers == 'true'"
LIBRARY_KINDS = {"lib", "rlib", "dylib", "cdylib", "staticlib", "proc-macro"}


class CoverageError(Exception):
    """Malformed or unsupported input: the coverage cannot be decided."""


# ---------------------------------------------------------------------------
# Workflow YAML (block subset)
# ---------------------------------------------------------------------------


class Scalar(str):
    """A string scalar that remembers where it starts.

    `line` is the line of the key or item; `body_line` the line of the first content line
    (the next line for block scalars).
    """

    line: int
    body_line: int

    def __new__(cls, value: str, line: int, body_line: int | None = None) -> "Scalar":
        scalar = super().__new__(cls, value)
        scalar.line = line
        scalar.body_line = line if body_line is None else body_line
        return scalar


class Mapping(dict):
    line: int = 0


class Sequence(list):
    line: int = 0


_KEY = re.compile(
    r"""(?P<key>"(?:[^"\\]|\\.)*"|'(?:[^']|'')*'|[A-Za-z0-9_$][A-Za-z0-9_$.\-/ ]*?)[ ]*:(?:[ ]+(?P<rest>.*)|[ ]*)$"""
)
_BLOCK_HEADER = re.compile(r"([|>])(?:([+-])([1-9])?|([1-9])([+-])?)?")


def _is_item(text: str) -> bool:
    return text == "-" or text.startswith("- ")


def _strip_comment(text: str) -> str:
    """Drops a ` #` comment from a plain scalar."""
    match = re.search(r"(^|[ \t])#", text)
    return (text[: match.start()] if match else text).rstrip()


class _Reader:
    def __init__(self, text: str, source: str):
        self.source = source
        self.lines = text.replace("\r\n", "\n").split("\n")
        self.index = 0
        for number, line in enumerate(self.lines, 1):
            body = line.lstrip(" ")
            if body.startswith("\t"):
                self.fail(number, "tab indentation is not valid YAML")
            if line.startswith(("---", "...")) and line[3:4] in ("", " "):
                self.fail(number, "document markers and multi-document files are not supported")
            if line.startswith("%"):
                self.fail(number, "YAML directives are not supported")

    def fail(self, line: int, message: str):
        raise CoverageError(f"{self.source}:{line}: {message}")

    def next_content(self) -> int | None:
        index = self.index
        while index < len(self.lines):
            stripped = self.lines[index].strip()
            if stripped and not stripped.startswith("#"):
                return index
            index += 1
        return None

    def indent(self, index: int) -> int:
        line = self.lines[index]
        return len(line) - len(line.lstrip(" "))

    def document(self):
        first = self.next_content()
        if first is None:
            self.fail(1, "empty workflow")
        if self.indent(first):
            self.fail(first + 1, "the document must start at column 0")
        node = self.block(0)
        rest = self.next_content()
        if rest is not None:
            self.fail(rest + 1, "unexpected content (inconsistent indentation?)")
        return node

    def block(self, indent: int):
        index = self.next_content()
        if _is_item(self.lines[index][indent:]):
            return self.sequence(indent)
        return self.mapping(indent)

    def mapping(self, indent: int) -> Mapping:
        result = Mapping()
        result.line = (self.next_content() or 0) + 1
        while True:
            index = self.next_content()
            if index is None or self.indent(index) < indent:
                return result
            if self.indent(index) > indent:
                self.fail(index + 1, "unexpected indentation")
            text = self.lines[index][indent:]
            if _is_item(text):
                self.fail(index + 1, "sequence item where a mapping key was expected")
            match = _KEY.match(text)
            if not match:
                self.fail(index + 1, f"expected `key: value`, found {text.strip()!r}")
            key = self.unquote(match["key"], index)
            if key in result:
                self.fail(index + 1, f"duplicate key {key!r}")
            self.index = index + 1
            result[key] = self.value(match["rest"] or "", indent, index)

    def sequence(self, indent: int) -> Sequence:
        result = Sequence()
        result.line = (self.next_content() or 0) + 1
        while True:
            index = self.next_content()
            if index is None or self.indent(index) < indent:
                return result
            text = self.lines[index][indent:]
            if self.indent(index) > indent or not _is_item(text):
                if self.indent(index) == indent:
                    return result
                self.fail(index + 1, "unexpected indentation")
            after = text[1:]
            if not after.strip() or after.strip().startswith("#"):
                self.index = index + 1
                nested = self.next_content()
                if nested is not None and self.indent(nested) > indent:
                    result.append(self.block(self.indent(nested)))
                else:
                    result.append(None)
                continue
            column = indent + 1 + len(after) - len(after.lstrip(" "))
            content = self.lines[index][column:]
            if _is_item(content) or _KEY.match(content):
                # The item is a nested block that starts on the dash line.
                self.lines[index] = " " * column + content
                self.index = index
                result.append(self.block(column))
            else:
                self.index = index + 1
                result.append(self.inline(content, index, indent))

    def value(self, rest: str, indent: int, index: int):
        text = rest.strip()
        if not text or text.startswith("#"):
            nested = self.next_content()
            if nested is not None and self.indent(nested) > indent:
                return self.block(self.indent(nested))
            if nested is not None and self.indent(nested) == indent and _is_item(self.lines[nested][indent:]):
                return self.sequence(indent)
            return None
        if text[0] in "|>":
            return self.block_scalar(_strip_comment(text), indent, index)
        return self.inline(text, index, indent)

    def unquote(self, text: str, index: int) -> str:
        if text.startswith('"'):
            try:
                return json.loads(text)
            except json.JSONDecodeError:
                self.fail(index + 1, f"unsupported escape in {text}")
        if text.startswith("'"):
            return text[1:-1].replace("''", "'")
        return text

    def inline(self, text: str, index: int, parent: int) -> Scalar | Sequence | Mapping:
        line = index + 1
        if text[0] in "&*!":
            self.fail(line, "anchors, aliases and tags are not supported")
        if text[0] in "\"'":
            quote = text[0]
            pattern = r'"(?:[^"\\]|\\.)*"' if quote == '"' else r"'(?:[^']|'')*'"
            match = re.match(pattern, text)
            if not match:
                self.fail(line, "multi-line or unterminated quoted scalars are not supported")
            if _strip_comment(text[match.end():]).strip():
                self.fail(line, f"unexpected text after the quoted scalar: {text!r}")
            return Scalar(self.unquote(match.group(), index), line)
        if text[0] == "{":
            if _strip_comment(text) != "{}":
                self.fail(line, "flow mappings are not supported")
            mapping = Mapping()
            mapping.line = line
            return mapping
        if text[0] == "[":
            return self.flow_sequence(text, line)
        value = _strip_comment(text)
        # A plain scalar continues on more-indented lines.
        while True:
            following = self.next_content()
            if following is None or self.indent(following) <= parent:
                break
            value += " " + _strip_comment(self.lines[following].strip())
            self.index = following + 1
        if re.search(r":( |$)", value):
            self.fail(line, f"plain scalar contains ': '; quote it: {value!r}")
        return Scalar(value, line)

    def flow_sequence(self, text: str, line: int) -> Sequence:
        """Reads `[a, "b", 'c']` on one line; a `#` inside a quoted item is content."""
        items, current, quote, index, closed = [], "", None, 1, None
        item_start = True
        while index < len(text):
            character = text[index]
            index += 1
            if quote:
                current += character
                if quote == '"' and character == "\\" and index < len(text):
                    current += text[index]
                    index += 1
                elif character == quote and quote == "'" and text[index : index + 1] == "'":
                    current += "'"
                    index += 1
                elif character == quote:
                    quote = None
                continue
            if character in "\"'" and item_start:
                quote = character
            elif character == ",":
                items.append(current)
                current, item_start = "", True
                continue
            elif character == "]":
                closed = index
                break
            elif character in "[{":
                self.fail(line, "nested flow collections are not supported")
            current += character
            if character not in " \t":
                item_start = False
        if quote:
            self.fail(line, "unterminated quoted scalar in a flow sequence")
        if closed is None:
            self.fail(line, "flow sequences must close on the same line")
        if _strip_comment(text[closed:]).strip():
            self.fail(line, f"unexpected text after the flow sequence: {text!r}")
        result = Sequence()
        result.line = line
        if not items and not current.strip():
            return result
        for item in [*items, current]:
            item = item.strip()
            if not item or item[0] in "&*!":
                self.fail(line, "empty items, anchors and tags are not supported in flow sequences")
            result.append(Scalar(self.unquote(item, line - 1), line))
        return result

    def block_scalar(self, header: str, indent: int, index: int) -> Scalar:
        match = _BLOCK_HEADER.fullmatch(header)
        if not match:
            self.fail(index + 1, f"unsupported block scalar header {header!r}")
        style = match[1]
        chomp = match[2] or match[5] or ""
        explicit = match[3] or match[4]
        collected = []
        cursor = index + 1
        while cursor < len(self.lines):
            line = self.lines[cursor]
            if line.strip() and self.indent(cursor) <= indent:
                break
            collected.append(line)
            cursor += 1
        self.index = cursor
        content = [line for line in collected if line.strip()]
        if not content:
            trailing = len(collected)
            return Scalar("\n" * trailing if chomp == "+" else "", index + 1, index + 2)
        column = indent + int(explicit) if explicit else min(
            len(line) - len(line.lstrip(" ")) for line in content[:1]
        )
        body = []
        for offset, line in enumerate(collected):
            if line.strip() and len(line) - len(line.lstrip(" ")) < column:
                self.fail(index + 2 + offset, "block scalar line is less indented than its first line")
            body.append(line[column:] if line.strip() else "")
        while body and body[-1] == "":
            body.pop()
        trailing = len(collected) - len(body)
        if style == "|":
            text = "\n".join(body)
        else:
            text = ""
            previous = None
            for line in body:
                if not line:
                    text += "\n"
                    previous = "blank"
                elif line.startswith(" "):
                    text += ("\n" if previous in ("text", "more") else "") + line
                    previous = "more"
                else:
                    text += (" " if previous == "text" else "\n" if previous == "more" else "") + line
                    previous = "text"
        if chomp == "-":
            pass
        elif chomp == "+":
            text += "\n" * (trailing + 1)
        else:
            text += "\n"
        return Scalar(text, index + 1, index + 2)


def parse_yaml(text: str, source: str):
    """Parses the block YAML subset of the workflows; raises `CoverageError` on anything else."""
    return _Reader(text, source).document()


# ---------------------------------------------------------------------------
# Workflow steps that Required Rust CI depends on
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class Step:
    workflow: str
    job: str
    run: Scalar


def _load_workflow(root: Path, path: Path) -> Mapping:
    relative = path.relative_to(root).as_posix()
    try:
        text = path.read_text()
    except OSError as error:
        raise CoverageError(f"{relative}: cannot read workflow: {error}") from error
    document = parse_yaml(text, relative)
    if not isinstance(document, Mapping) or not isinstance(document.get("jobs"), Mapping):
        raise CoverageError(f"{relative}: workflow has no `jobs` mapping")
    return document


def _truthy(value) -> bool:
    return value is not None and str(value).strip().lower() not in ("", "false")


def _working_directory(node) -> str | None:
    if not isinstance(node, Mapping):
        return None
    defaults = node.get("defaults")
    run = defaults.get("run") if isinstance(defaults, Mapping) else None
    return run.get("working-directory") if isinstance(run, Mapping) else None


def _condition(value) -> str:
    """Normalizes a job condition: collapses whitespace and drops optional `${{ }}`."""
    text = " ".join(str(value).split())
    match = re.fullmatch(r"\$\{\{\s*(.*?)\s*\}\}", text)
    return match[1] if match else text


def _needs(job) -> list[str]:
    needs = job.get("needs") if isinstance(job, Mapping) else None
    needs = [needs] if isinstance(needs, str) else needs or []
    return [str(need) for need in needs]


def _selected_by_changes(jobs: Mapping, job: Mapping) -> bool:
    """Whether a rust.yml job's `if` is the container-suite selection and can see it: the job
    needs `changes` directly and `changes` publishes `has_db_containers`."""
    changes = jobs.get("changes")
    outputs = changes.get("outputs") if isinstance(changes, Mapping) else None
    return (
        _condition(job["if"]) == SELECTION
        and "changes" in _needs(job)
        and isinstance(outputs, Mapping)
        and "has_db_containers" in outputs
    )


def _always_runs(jobs: Mapping, job_id: str, *, top: bool, seen: tuple = ()) -> bool:
    """Whether a job runs whenever its workflow does.

    It has no `if` (in rust.yml: none, or exactly the container-suite selection, which
    check-results.py enforces) and every job it `needs` always runs too.
    """
    job = jobs.get(job_id)
    if not isinstance(job, Mapping) or job_id in seen:
        return False
    if "if" in job and not (top and _selected_by_changes(jobs, job)):
        return False
    return all(_always_runs(jobs, need, top=top, seen=(*seen, job_id)) for need in _needs(job))


def _default_shell(node) -> str | None:
    if not isinstance(node, Mapping):
        return None
    defaults = node.get("defaults")
    run = defaults.get("run") if isinstance(defaults, Mapping) else None
    return run.get("shell") if isinstance(run, Mapping) else None


def required_steps(root: Path) -> list[Step]:
    """Returns the `run` steps that `Required Rust CI` depends on and that always run."""
    directory = root / ".github" / "workflows"
    entry_path = directory / ENTRY_WORKFLOW
    if not entry_path.is_file():
        raise CoverageError(f".github/workflows/{ENTRY_WORKFLOW}: missing")
    entry = _load_workflow(root, entry_path)
    jobs = entry["jobs"]
    gate = jobs.get(GATE_JOB)
    if not isinstance(gate, Mapping):
        raise CoverageError(f".github/workflows/{ENTRY_WORKFLOW}: no `{GATE_JOB}` job")
    if not _needs(gate):
        raise CoverageError(f".github/workflows/{ENTRY_WORKFLOW}: `{GATE_JOB}` needs no jobs")
    steps: list[Step] = []
    # The gate waits for its needs and, through them, for theirs.
    pending, visited = list(_needs(gate)), set()
    while pending:
        job_id = pending.pop(0)
        if job_id in visited:
            continue
        visited.add(job_id)
        job = jobs.get(job_id)
        if job is None:
            raise CoverageError(
                f".github/workflows/{ENTRY_WORKFLOW}:{gate.line}: `{GATE_JOB}` depends on unknown job {job_id!r}"
            )
        if _always_runs(jobs, job_id, top=True):
            _collect(root, entry_path, entry, job_id, job, stack=(entry_path,), steps=steps)
        pending += _needs(job)
    return steps


def _collect(root, path, workflow, job_id, job, *, stack, steps):
    relative = path.relative_to(root).as_posix()
    if not isinstance(job, Mapping):
        raise CoverageError(f"{relative}: job {job_id!r} is not a mapping")
    if _truthy(job.get("continue-on-error")):
        return
    uses = job.get("uses")
    if uses is not None:
        if not str(uses).startswith("./.github/workflows/"):
            return
        called = root / str(uses)[2:]
        if not called.is_file():
            raise CoverageError(f"{relative}:{uses.line}: job {job_id!r} calls missing workflow {uses}")
        if called in stack:
            raise CoverageError(f"{relative}:{uses.line}: reusable workflow cycle through {uses}")
        document = _load_workflow(root, called)
        for called_id, called_job in document["jobs"].items():
            if _always_runs(document["jobs"], str(called_id), top=False):
                _collect(
                    root, called, document, f"{job_id}/{called_id}", called_job,
                    stack=(*stack, called), steps=steps,
                )
        return
    directory = _working_directory(job) or _working_directory(workflow)
    shell = _default_shell(job) or _default_shell(workflow)
    items = job.get("steps") or []
    if not isinstance(items, list):
        raise CoverageError(f"{relative}: job {job_id!r} `steps` is not a list")
    for step in items:
        if not isinstance(step, Mapping):
            raise CoverageError(f"{relative}: job {job_id!r} has a step that is not a mapping")
        run = step.get("run")
        if run is None or "if" in step or _truthy(step.get("continue-on-error")):
            continue
        if not isinstance(run, Scalar):
            raise CoverageError(f"{relative}:{step.line}: `run` is not a string")
        if str(step.get("working-directory", directory) or ".").rstrip("/") not in (".", ""):
            continue
        # The default shell (`bash -e`) and `shell: bash` (`bash -eo pipefail`) stop at a failing
        # command; a custom shell may not.
        if step.get("shell", shell) not in (None, "bash"):
            continue
        steps.append(Step(relative, job_id, run))


# ---------------------------------------------------------------------------
# cargo test commands
# ---------------------------------------------------------------------------


@dataclass
class CargoTest:
    location: str
    packages: list[str] = field(default_factory=list)
    workspace: bool = False
    exclude: list[str] = field(default_factory=list)
    features: list[str] = field(default_factory=list)
    all_features: bool = False
    no_default_features: bool = False
    target_flags: set[str] = field(default_factory=set)
    test_patterns: list[str] = field(default_factory=list)
    bin_patterns: list[str] = field(default_factory=list)
    other_targets: bool = False
    incomplete: list[str] = field(default_factory=list)


_GITHUB_EXPRESSION = re.compile(r"\$\{\{.*?\}\}")
_UNRESOLVED = "${{expression}}"
_OPERATOR_CHARACTERS = set("();<>|&")
_STATUS_HIDING = {"|", "||", "&", "|&", "&&"}
_CONDITIONAL_BEFORE = {"||", "&&"}
_CONTROL_WORDS = {
    "cd", "pushd", "popd", "exit", "return", "exec", "if", "then", "else", "elif", "while",
    "until", "for", "do", "case", "select", "function", "{", "trap", "source", ".", "eval",
}
_ASSIGNMENT = re.compile(r"[A-Za-z_][A-Za-z0-9_]*=.*")
_CARGO_FLAGS = {
    "--workspace", "--all", "--all-features", "--no-default-features", "--tests", "--all-targets",
    "--lib", "--bins", "--examples", "--benches", "--doc", "--no-run", "--no-fail-fast", "--locked",
    "--frozen", "--offline", "--release", "-q", "--quiet", "-v", "-vv", "--verbose", "--keep-going",
    "--future-incompat-report", "--ignore-rust-version", "--timings",
}
_CARGO_VALUES = {
    "-p", "--package", "--exclude", "-F", "--features", "--test", "--bin", "--example", "--bench",
    "-j", "--jobs", "--target", "--target-dir", "--profile", "--color", "--message-format",
    "--config", "-Z", "--manifest-path", "--lockfile-path",
}
_LIBTEST_FLAGS = {
    "--nocapture", "--no-capture", "--show-output", "-q", "--quiet", "--include-ignored",
    "--report-time", "--ensure-time", "--force-run-in-process", "--shuffle",
}
_LIBTEST_VALUES = {"--test-threads", "--color", "--format", "--logfile", "--shuffle-seed", "-Z"}
_LIBTEST_NARROWING = {"--ignored", "--exact", "--list", "--skip"}


def _unresolved(value: str) -> bool:
    return "$" in value


def parse_cargo_test(arguments: list[str], location: str) -> CargoTest:
    """Parses the arguments after `cargo test`."""
    command = CargoTest(location)
    position = 0

    def take(option: str, inline: str | None) -> str:
        nonlocal position
        if inline is not None:
            return inline
        if position >= len(arguments):
            raise CoverageError(f"{location}: `cargo test {option}` is missing its value")
        value = arguments[position]
        position += 1
        return value

    while position < len(arguments):
        token = arguments[position]
        position += 1
        if token == "--":
            _parse_libtest(arguments[position:], command)
            break
        if not token.startswith("-") or token == "-":
            command.incomplete.append(f"test-name filter {token!r}")
            continue
        option, inline = token, None
        if token.startswith("--") and "=" in token:
            option, inline = token.split("=", 1)
        elif token[:2] in ("-p", "-F", "-j", "-Z") and len(token) > 2:
            option, inline = token[:2], token[2:]
        if option in _CARGO_FLAGS and inline is None or option == "--timings":
            if option in ("--workspace", "--all"):
                command.workspace = True
            elif option == "--all-features":
                command.all_features = True
            elif option == "--no-default-features":
                command.no_default_features = True
            elif option in ("--tests", "--all-targets", "--lib", "--bins", "--examples", "--benches", "--doc"):
                command.target_flags.add(option)
            elif option == "--no-run":
                command.incomplete.append("--no-run")
            continue
        if option not in _CARGO_VALUES:
            raise CoverageError(
                f"{location}: unrecognized `cargo test` option {token!r}; teach "
                f"scripts/ci/check-db-container-coverage.py about it so coverage stays provable"
            )
        value = take(option, inline)
        if option in ("-p", "--package"):
            if _unresolved(value):
                command.incomplete.append(f"unresolved package {value!r}")
            else:
                command.packages.append(value)
        elif option == "--exclude":
            if _unresolved(value):
                command.incomplete.append(f"unresolved exclusion {value!r}")
            command.exclude.append(value)
        elif option in ("-F", "--features"):
            command.features += [item for item in re.split(r"[ ,]+", value) if item and not _unresolved(item)]
        elif option == "--test":
            command.test_patterns.append(value)
        elif option == "--bin":
            command.bin_patterns.append(value)
        elif option in ("--example", "--bench"):
            command.other_targets = True
        elif option == "--manifest-path":
            command.incomplete.append("--manifest-path")
    return command


def _parse_libtest(arguments: list[str], command: CargoTest) -> None:
    position = 0
    while position < len(arguments):
        token = arguments[position]
        position += 1
        option = token.split("=", 1)[0]
        if not token.startswith("-"):
            command.incomplete.append(f"test-name filter {token!r}")
        elif option in _LIBTEST_NARROWING:
            command.incomplete.append(option)
            if option == "--skip" and "=" not in token:
                position += 1
        elif option in _LIBTEST_FLAGS:
            continue
        elif option in _LIBTEST_VALUES:
            if "=" not in token:
                if position >= len(arguments):
                    raise CoverageError(f"{command.location}: test harness option {option} is missing its value")
                position += 1
        else:
            raise CoverageError(
                f"{command.location}: unrecognized test harness option {token!r}; teach "
                f"scripts/ci/check-db-container-coverage.py about it so coverage stays provable"
            )


def cargo_tests(step: Step) -> list[CargoTest]:
    """Returns the `cargo test` commands of a step's `run` script."""
    commands: list[CargoTest] = []
    # Reasons why commands after this point may not run, or not in the checkout root.
    hazards: list[str] = []
    lines = _GITHUB_EXPRESSION.sub(_UNRESOLVED, str(step.run)).split("\n")
    index = 0
    while index < len(lines):
        start = index
        logical = lines[index]
        while index + 1 < len(lines) and (
            logical.endswith("\\") or re.search(r"(&&|\|\||\|)\s*$", logical)
        ):
            # A trailing backslash, `&&`, `||` or `|` continues the command on the next line.
            index += 1
            logical = (logical[:-1] if logical.endswith("\\") else logical) + " " + lines[index]
        index += 1
        if not logical.strip() or logical.strip().startswith("#"):
            continue
        location = f"{step.workflow}:{step.run.body_line + start}"
        has_cargo = re.search(r"(^|[\s;&|(])cargo(\s|$)", logical) is not None
        lexer = shlex.shlex(logical, posix=True, punctuation_chars=True)
        lexer.whitespace_split = True
        try:
            tokens = list(lexer)
        except ValueError as error:
            if has_cargo:
                raise CoverageError(f"{location}: cannot parse shell command: {error}") from error
            # Another line we cannot read (a multi-line string, say): nothing after it counts.
            hazards.append(f"follows unparsable shell at line {step.run.body_line + start}")
            continue
        segment: list[str] = []
        before = None
        position = 0
        while position <= len(tokens):
            token = tokens[position] if position < len(tokens) else ";"
            position += 1
            if not token or not set(token) <= _OPERATOR_CHARACTERS:
                segment.append(token)
                continue
            if "<<" in token:
                # A heredoc: the lines that follow are data, not commands.
                hazards.append("follows a heredoc")
            if "<" in token or ">" in token:
                # A redirection: drop its file descriptor and target, the command goes on.
                if segment and segment[-1].isdigit():
                    segment.pop()
                position += 1
                continue
            words = _command_words(segment)
            segment = []
            command = _cargo_test(words, location)
            if command is not None:
                command.incomplete += hazards
                if before in _CONDITIONAL_BEFORE:
                    command.incomplete.append(f"runs only depending on the command before `{before}`")
                if token in _STATUS_HIDING:
                    # Under the default `bash -e` (no pipefail) a pipe, `&`, or a command list
                    # after it can turn its failure into a passing step.
                    command.incomplete.append(f"followed by `{token}`, which can hide its exit status")
                commands.append(command)
            elif words[:1] == ["set"] and any(
                word.startswith("+") and ("e" in word or word == "+o") for word in words[1:]
            ):
                hazards.append("follows `set +e`, which lets a failing command pass the step")
            elif words and (words[0] in _CONTROL_WORDS or words[0].endswith("()")):
                # Control flow, an early exit or a directory change: later commands may not run,
                # or not in the checkout root.
                hazards.append(f"follows `{words[0]}`")
            if "(" in token or ")" in token:
                hazards.append("follows a subshell or function definition")
            before = token
    return commands


def _command_words(segment: list[str]) -> list[str]:
    """Drops leading `NAME=value` assignments."""
    position = 0
    while position < len(segment) and _ASSIGNMENT.fullmatch(segment[position]):
        position += 1
    return segment[position:]


def _cargo_test(words: list[str], location: str) -> CargoTest | None:
    if not words or words[0] != "cargo":
        return None
    words = words[1:]
    if words and words[0].startswith("+"):
        words = words[1:]
    if not words or words[0] != "test":
        return None
    return parse_cargo_test(words[1:], location)


# ---------------------------------------------------------------------------
# Container test targets
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class Target:
    package: str
    kind: str
    name: str
    features: frozenset[str]
    # Cargo's `test` flag: whether `cargo test` without target flags (and `--tests`) runs it.
    test: bool = True

    @property
    def label(self) -> str:
        return f"{self.package} {self.kind} `{self.name}`"

    def suggestion(self) -> str:
        selection = "--lib" if self.kind == "lib" else f"--{self.kind} {self.name}"
        return f"cargo test --locked -p {self.package} --features {','.join(sorted(self.features))} {selection}"


_CFG_CALL = re.compile(r"\b(cfg_attr|cfg)\s*!?\s*\(")
_CRATE_CFG = re.compile(r"#!\[\s*cfg\s*\(")
_MODULE = re.compile(
    r"(?P<attributes>(?:#\[[^\]]*\]\s*)*)(?:pub(?:\s*\([^)]*\))?\s+)?"
    r"mod\s+(?P<name>[A-Za-z_][A-Za-z0-9_]*)\s*(?P<end>[;{])"
)
_PATH_ATTRIBUTE = re.compile(r'#\[\s*path\s*=\s*"([^"]+)"\s*\]')
_GATE = re.compile(r'feature\s*=\s*"' + re.escape(FEATURE) + '"')


_RAW_STRING = re.compile(r'b?r(#*)"')
_CHAR = re.compile(r"'(?:\\u\{[0-9A-Fa-f]+\}|\\.|[^\\'\n])'")


def _scan(text: str) -> tuple[str, str]:
    """Returns `text` with comments blanked, and a copy with string and char literals blanked too.

    Both keep every offset (and newline) of `text`, so brace matching on the second copy lines
    up with attribute parsing on the first.
    """
    code, bare = [], []
    index, length = 0, len(text)

    def blank(chunk: str) -> str:
        return re.sub(r"[^\n]", " ", chunk)

    while index < length:
        if text.startswith("//", index):
            end = text.find("\n", index)
            end = length if end < 0 else end
        elif text.startswith("/*", index):
            depth, end = 0, index
            while end < length:
                if text.startswith("/*", end):
                    depth, end = depth + 1, end + 2
                elif text.startswith("*/", end):
                    depth, end = depth - 1, end + 2
                    if depth == 0:
                        break
                else:
                    end += 1
        else:
            end = None
        if end is not None:
            chunk = blank(text[index:end])
            code.append(chunk)
            bare.append(chunk)
            index = end
            continue
        previous = text[index - 1] if index else ""
        raw = _RAW_STRING.match(text, index) if not (previous.isalnum() or previous == "_") else None
        if raw:
            close = text.find('"' + raw[1], raw.end())
            end = length if close < 0 else close + 1 + len(raw[1])
        elif text[index] == '"':
            end = index + 1
            while end < length and text[end] != '"':
                end += 2 if text[end] == "\\" else 1
            end = min(end + 1, length)
        elif text[index] == "'" and _CHAR.match(text, index):
            end = _CHAR.match(text, index).end()
        else:
            code.append(text[index])
            bare.append(text[index])
            index += 1
            continue
        literal = text[index:end]
        code.append(literal)
        bare.append(literal[0] + blank(literal[1:-1]) + literal[-1] if len(literal) > 1 else literal)
        index = end
    return "".join(code), "".join(bare)


_SCANNED: dict[Path, tuple[str, str]] = {}


def _scanned(path: Path) -> tuple[str, str]:
    if path not in _SCANNED:
        try:
            text = path.read_text()
        except OSError as error:
            raise CoverageError(f"{path}: cannot read target source: {error}") from error
        _SCANNED[path] = _scan(text)
    return _SCANNED[path]


def _source(path: Path) -> str:
    return _scanned(path)[0]


@dataclass(frozen=True)
class _InlineModule:
    start: int
    end: int
    name: str
    predicates: tuple[str, ...]


def _inline_modules(code: str, bare: str) -> list[_InlineModule]:
    """Returns the inline `mod name { ... }` blocks with their spans and cfg predicates."""
    modules = []
    for match in _MODULE.finditer(bare):
        if match["end"] != "{":
            continue
        depth, index = 0, match.end() - 1
        while index < len(bare):
            depth += {"{": 1, "}": -1}.get(bare[index], 0)
            if depth == 0:
                break
            index += 1
        attributes = code[match.start("attributes") : match.end("attributes")]
        modules.append(_InlineModule(match.start(), index, match["name"], tuple(cfg_predicates(attributes))))
    return modules


def _enclosing(modules: list[_InlineModule], position: int) -> list[_InlineModule]:
    return sorted((module for module in modules if module.start < position < module.end), key=lambda module: module.start)


def _parenthesized(text: str, start: int) -> str | None:
    """Returns the text inside the parentheses that open at `text[start]`."""
    depth = 0
    for index in range(start, len(text)):
        depth += {"(": 1, ")": -1}.get(text[index], 0)
        if depth == 0:
            return text[start + 1 : index]
    return None


def cfg_predicates(
    text: str, pattern: re.Pattern = _CFG_CALL, *, ignores: list | None = None, first: bool = False
) -> list[str]:
    """Returns the predicates of the `cfg(...)`, `cfg!(...)` and `cfg_attr(...)` in `text`
    (with `first`, only of the one at the start of `text`).

    The predicates of `cfg_attr(predicate, ..., ignore, ...)` are also appended to `ignores`.
    """
    predicates = []
    for match in [pattern.match(text)] if first else pattern.finditer(text):
        if match is None:
            continue
        content = _parenthesized(text, match.end() - 1)
        if content is None:
            continue
        if match.groups() and match[1] == "cfg_attr":
            parts = _split_predicates(content) or [""]
            content = parts[0]
            if ignores is not None and any(re.fullmatch(r"ignore\b.*", part, re.DOTALL) for part in parts[1:]):
                ignores.append(" ".join(content.split()))
        predicates.append(" ".join(content.split()))
    return predicates


# Platform predicates and their value on the CI runner (ubuntu-latest, x86_64 Linux).
_PLATFORM = {
    # `debug_assertions` is left out on purpose: it depends on the profile (`--release`).
    "test": True, "unix": True, "windows": False,
    'target_os = "linux"': True, 'target_family = "unix"': True, 'target_arch = "x86_64"': True,
    'target_pointer_width = "64"': True, 'target_env = "gnu"': True,
    'target_os = "windows"': False, 'target_os = "macos"': False, 'target_os = "ios"': False,
    'target_os = "android"': False, 'target_os = "freebsd"': False, 'target_family = "windows"': False,
    'target_family = "wasm"': False, 'target_vendor = "apple"': False, 'target_env = "msvc"': False,
}


def _cfg(predicate: str, label: str) -> tuple[set[str], bool]:
    """Evaluates a cfg predicate: the features it requires and its platform value on CI."""
    predicate = " ".join(predicate.split())
    feature = re.fullmatch(r'feature\s*=\s*"([^"]+)"', predicate)
    if feature:
        return {feature[1]}, True
    call = re.fullmatch(r"(all|any|not)\s*\((.*)\)", predicate, re.DOTALL)
    if call:
        parts = [_cfg(part, label) for part in _split_predicates(call[2])]
        if call[1] == "all":
            return set().union(*(features for features, _ in parts)), all(value for _, value in parts)
        if any(features for features, _ in parts):
            raise CoverageError(
                f"{label}: cannot decide the features of `cfg({predicate})`; gate container tests "
                f"with `feature = ...` predicates, combined only with `all(...)`, or use `required-features`"
            )
        values = [value for _, value in parts]
        return set(), (any(values) if call[1] == "any" else not values[0] if len(values) == 1 else False)
    normalized = re.sub(r"\s*=\s*", " = ", predicate)
    if normalized not in _PLATFORM:
        raise CoverageError(
            f"{label}: cannot decide `cfg({predicate})` for the Linux CI runner; add it to "
            f"_PLATFORM in scripts/ci/check-db-container-coverage.py if it is a platform predicate"
        )
    return set(), _PLATFORM[normalized]


def cfg_features(predicate: str, label: str) -> set[str]:
    """Returns the features a cfg predicate requires; rejects predicates it cannot decide and
    predicates that are false on the Linux CI runner whatever the features.

    Decidable: `feature = "x"`, the platform predicates in `_PLATFORM`, `all(...)` of decidable
    predicates, and `any`/`not` over platform predicates only.
    """
    features, value = _cfg(predicate, label)
    if not value:
        raise CoverageError(f"{label}: `cfg({predicate})` is never true on the Linux CI runner")
    return features


def module_files(root_file: Path, label: str) -> list[tuple[Path, tuple[str, ...]]]:
    """Returns the root file and the `mod name;` files it reaches, each with the cfg predicates
    of the `mod` declarations (inline ancestors included) on the way.

    A `mod name;` whose file does not exist is an error: its tests could otherwise go unseen.
    """
    # A file reached through several `mod` declarations (`#[path]`) is one instance per set of
    # inherited cfgs, so each instance's conditions count.
    files: dict[tuple[Path, frozenset[str]], tuple[str, ...]] = {}
    pending: list[tuple[Path, bool, tuple[str, ...]]] = [(root_file, True, ())]
    while pending:
        path, owns_directory, inherited = pending.pop()
        key = (path, frozenset(inherited))
        if key in files:
            continue
        files[key] = inherited
        code, bare = _scanned(path)
        inline = _inline_modules(code, bare)
        base = path.parent if owns_directory or path.name == "mod.rs" else path.parent / path.stem
        for match in _MODULE.finditer(bare):
            if match["end"] == "{":
                continue
            attributes = code[match.start("attributes") : match.end("attributes")]
            ancestors = _enclosing(inline, match.start())
            directory = base.joinpath(*(module.name for module in ancestors))
            predicates = (
                *inherited,
                *(predicate for module in ancestors for predicate in module.predicates),
                *cfg_predicates(attributes),
            )
            explicit = _PATH_ATTRIBUTE.search(attributes)
            name = match["name"]
            if explicit:
                candidates = [((directory if ancestors else path.parent) / explicit[1], True)]
            else:
                candidates = [(directory / f"{name}.rs", False), (directory / name / "mod.rs", True)]
            found = [(candidate, owns) for candidate, owns in candidates if candidate.is_file()]
            if not found:
                raise CoverageError(
                    f"{label}: cannot find the file of `mod {name};` declared in {path} (looked for "
                    f"{', '.join(str(candidate) for candidate, _ in candidates)})"
                )
            candidate, owns = found[0]
            pending.append((candidate, owns, predicates))
    return [(path, inherited) for (path, _), inherited in files.items()]


_ATTRIBUTE_GROUP = re.compile(r"(?:#\[[^\]]*\]\s*)+")
_CFG_ATTRIBUTE = re.compile(r"#\[\s*cfg\s*\(")
_IGNORE_ATTRIBUTE = re.compile(r"#\[\s*ignore\b|\bignore\s*[,)=]")


def gate_features(root_file: Path, label: str) -> set[str] | None:
    """Returns the features the container-test gates of a target need, or None without gates.

    Each gate contributes the features of its own cfg, of the other `#[cfg]` attributes on the
    same item, of the inline modules around it and of the `mod` declarations that reach its
    file. A gated item that is also ignored (`#[ignore]`, `cfg_attr(..., ignore)`) is an error.
    """
    needed: set[str] | None = None
    for path, inherited in module_files(root_file, label):
        code, bare = _scanned(path)
        inline = _inline_modules(code, bare)
        groups = list(_ATTRIBUTE_GROUP.finditer(bare))
        for match in _CFG_CALL.finditer(bare):
            predicates = cfg_predicates(code[match.start():], _CFG_CALL, first=True)
            if not predicates or not _GATE.search(predicates[0]):
                continue
            needed = (needed or set()) | cfg_features(predicates[0], label)
            group = next((group for group in groups if group.start() <= match.start() < group.end()), None)
            siblings: list[str] = []
            if group:
                attributes = code[group.start() : group.end()]
                if _IGNORE_ATTRIBUTE.search(bare[group.start() : group.end()]):
                    raise CoverageError(
                        f"{label}: a test gated on `{FEATURE}` is also ignored "
                        f"(`{' '.join(attributes.split())}`), so CI never runs it"
                    )
                siblings = cfg_predicates(attributes, _CFG_ATTRIBUTE)
            ancestors = _enclosing(inline, match.start())
            for predicate in (
                *siblings,
                *inherited,
                *(predicate for module in ancestors for predicate in module.predicates),
            ):
                needed |= cfg_features(predicate, label)
    return needed


def crate_cfg_features(root_file: Path, label: str) -> set[str]:
    """Returns the features a crate-level `#![cfg(...)]` requires."""
    return set().union(
        *(
            cfg_features(predicate, f"{label} (crate-level cfg)")
            for match in _CRATE_CFG.finditer(_scanned(root_file)[1])
            for predicate in cfg_predicates(_source(root_file)[match.start():], _CRATE_CFG, first=True)
        )
    )


def _split_predicates(text: str) -> list[str]:
    parts, depth, current = [], 0, ""
    for character in text:
        if character == "," and depth == 0:
            parts.append(current)
            current = ""
            continue
        depth += {"(": 1, ")": -1}.get(character, 0)
        current += character
    return [part.strip() for part in [*parts, current] if part.strip()]


def _target_kind(kinds: set[str]) -> str | None:
    if "test" in kinds:
        return "test"
    if "bin" in kinds:
        return "bin"
    if kinds & LIBRARY_KINDS:
        return "lib"
    return None


def container_targets(metadata: dict) -> list[Target]:
    """Returns every workspace target that needs `database-container-tests`."""
    members = set(metadata.get("workspace_members", []))
    targets = []
    for package in metadata.get("packages", []):
        if package["id"] not in members:
            continue
        declared = package.get("features") or {}
        found = []
        for target in package.get("targets", []):
            kinds = set(target.get("kind", []))
            if "custom-build" in kinds:
                continue
            kind = _target_kind(kinds)
            label = f"{package['name']} {kind or '/'.join(sorted(kinds))} `{target['name']}`"
            required = set(target.get("required-features") or [])
            source = Path(target["src_path"])
            gates = gate_features(source, label)
            if FEATURE not in required and gates is None:
                continue
            if kind is None:
                raise CoverageError(
                    f"{label} needs `{FEATURE}`, but only library, binary and integration-test "
                    f"targets are run by `cargo test`; move the container tests into one"
                )
            if FEATURE not in declared:
                raise CoverageError(
                    f"{label} is gated on `{FEATURE}`, which {package['name']} does not declare; "
                    f"the gated tests can never run"
                )
            for feature in required:
                if "/" in feature:
                    raise CoverageError(f"{label}: unsupported required feature {feature!r}")
            needed = required | {FEATURE} | (gates or set()) | crate_cfg_features(source, label)
            found.append(
                Target(package["name"], kind, target["name"], frozenset(needed), bool(target.get("test", True)))
            )
        if FEATURE in declared and not found:
            raise CoverageError(
                f"{package['name']} declares `{FEATURE}` but no test target uses it; remove the "
                f"feature or gate the container tests on it"
            )
        targets += found
    return sorted(targets, key=lambda target: (target.package, target.kind, target.name))


# ---------------------------------------------------------------------------
# Coverage
# ---------------------------------------------------------------------------


def active_features(package: dict, command: CargoTest) -> set[str]:
    """Returns the features of `package` that `command` enables, including implied ones."""
    declared = package.get("features") or {}
    name = package["name"]
    if command.all_features:
        active = set(declared)
    else:
        active = set()
        if not command.no_default_features and "default" in declared:
            active.add("default")
        for feature in command.features:
            owner, _, local = feature.rpartition("/")
            if not owner or owner == name:
                active.add(local)
    pending = list(active)
    while pending:
        for entry in declared.get(pending.pop(), []):
            if entry.startswith("dep:"):
                continue
            implied = entry.split("/", 1)[0] if "/" in entry else entry
            if implied.endswith("?"):
                continue
            if implied in declared and implied not in active:
                active.add(implied)
                pending.append(implied)
    return active


def covers(command: CargoTest, target: Target, package: dict, members: set[str]) -> bool:
    if command.incomplete:
        return False
    selected = members if command.workspace else set(command.packages)
    if target.package not in selected or any(
        fnmatch.fnmatchcase(target.package, pattern) for pattern in command.exclude
    ):
        return False
    flags = command.target_flags
    if not (flags or command.test_patterns or command.bin_patterns or command.other_targets):
        # Without target flags `cargo test` runs the targets whose `test` flag is set.
        chosen = target.test
    else:
        # `--tests` (also inside `--all-targets` for test targets) honours the `test` flag;
        # `--lib`, `--bins` and named targets select regardless.
        by_tests = target.test and ("--tests" in flags or (target.kind == "test" and "--all-targets" in flags))
        patterns = {"test": command.test_patterns, "bin": command.bin_patterns}.get(target.kind, [])
        explicit = {"lib": {"--lib", "--all-targets"}, "bin": {"--bins", "--all-targets"}}.get(target.kind, set())
        chosen = (
            by_tests
            or bool(explicit & flags)
            or any(fnmatch.fnmatchcase(target.name, pattern) for pattern in patterns)
        )
    return chosen and target.features <= active_features(package, command)


def cargo_metadata(root: Path) -> dict:
    try:
        result = subprocess.run(
            ["cargo", "metadata", "--no-deps", "--format-version", "1"],
            cwd=root,
            capture_output=True,
            text=True,
        )
    except OSError as error:
        raise CoverageError(f"cannot run cargo metadata: {error}") from error
    if result.returncode:
        raise CoverageError(f"cargo metadata failed in {root}:\n{result.stderr.strip()}")
    return json.loads(result.stdout)


def check(root: Path, out=sys.stdout, err=sys.stderr) -> int:
    _SCANNED.clear()
    try:
        metadata = cargo_metadata(root)
        targets = container_targets(metadata)
        steps = required_steps(root)
        commands = [command for step in steps for command in cargo_tests(step)]
    except CoverageError as error:
        print(f"::error::{error}", file=err)
        return 2
    members = set(metadata["workspace_members"])
    packages = {package["name"]: package for package in metadata["packages"] if package["id"] in members}
    names = {package["name"] for package in packages.values()}
    missing = []
    print(f"`{FEATURE}` targets: {len(targets)}", file=out)
    for target in targets:
        covering = [
            command.location for command in commands
            if covers(command, target, packages[target.package], names)
        ]
        features = ",".join(sorted(target.features))
        if covering:
            print(f"  {target.label} [{features}] <- {', '.join(covering)}", file=out)
        else:
            missing.append(target)
    for target in missing:
        print(
            f"::error::{target.label} needs `{','.join(sorted(target.features))}` but no step that "
            f"Required Rust CI depends on runs it; add for example `{target.suggestion()}` to "
            f".github/workflows/rust-db-containers.yml",
            file=err,
        )
    return 1 if missing else 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--root", type=Path, default=ROOT, help="repository root (default: this checkout)")
    args = parser.parse_args()
    return check(args.root.resolve())


if __name__ == "__main__":
    raise SystemExit(main())
