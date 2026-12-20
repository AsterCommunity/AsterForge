"""The tracked library files to scan, and the check of the findings against the exceptions."""

from __future__ import annotations

import subprocess
import tomllib
from pathlib import Path

import service_template

from error_types.model import GUIDE, RULES, SKIPPED_DIRS, Finding
from error_types.rules import file_findings, r7_stale_entries


def is_test_path(path: str) -> bool:
    parts = path.split("/")
    name = parts[-1]
    return (
        any(part in SKIPPED_DIRS for part in parts[:-1])
        or name in ("tests.rs", "test_support.rs")
        or name.endswith("_tests.rs")
    )


def module_files(path: str, name: str) -> tuple[str, ...]:
    """Where `mod name;` declared in `path` lives: siblings of a crate root or `mod.rs`, else
    children of the directory named after the declaring file. `name` may carry the inline
    modules around the declaration (`production/helpers` for `mod production { mod helpers; }`);
    `#[path]` is not followed."""
    directory, file = path.rsplit("/", 1)
    if file not in ("lib.rs", "main.rs", "mod.rs"):
        directory = f"{directory}/{file.removesuffix('.rs')}"
    return (f"{directory}/{name}.rs", f"{directory}/{name}/")


def crate_dirs_with_layer(root: Path, layer: str) -> list[str]:
    found = []
    for manifest in sorted(root.glob("crates/**/Cargo.toml")):
        relative = manifest.relative_to(root).as_posix()
        if any(part in SKIPPED_DIRS for part in relative.split("/")):
            continue
        data = tomllib.loads(manifest.read_text(encoding="utf-8"))
        declared = ((data.get("package") or {}).get("metadata") or {}).get("aster-forge") or {}
        if declared.get("layer") == layer:
            found.append(relative.rsplit("/", 1)[0] + "/")
    return found


def read_source(root: Path, name: str) -> str:
    """A tracked file's text; a service template file as cargo-generate renders it."""
    source = (root / name).read_text(encoding="utf-8", errors="replace")
    return service_template.render(source, root) if name.startswith("templates/") else source


def repository_findings(root: Path) -> tuple[list[Finding], int]:
    """Every violation in the tracked library sources under `crates/` (and R4's `operator_detail`
    reads in the service template under `templates/`), and the files scanned. Raises
    `rust_syntax.UnparsableSource` for a file the grammar does not parse."""
    files = subprocess.run(
        ["git", "ls-files", "-z", "crates/*.rs", "templates/*.rs"], cwd=root, check=True, capture_output=True, text=True
    ).stdout.split("\0")
    test_crates = tuple(crate_dirs_with_layer(root, "test"))
    sources = {
        name: read_source(root, name)
        for name in sorted(filter(None, files))
        if not name.startswith(test_crates) and not is_test_path(name)
    }
    # Test-only `mod x;` declarations first, so the declared files (and their children) are skipped.
    results = {name: file_findings(name, source) for name, source in sources.items()}
    test_prefixes = tuple(
        prefix
        for name, (_, modules, _keys) in results.items()
        for module in modules
        for prefix in module_files(name, module)
    )
    findings: list[Finding] = []
    r7_keys: set[tuple[str, str]] = set()
    scanned = 0
    for name, (found, _modules, keys) in results.items():
        if name.startswith(test_prefixes):
            continue
        scanned += 1
        findings += found
        r7_keys |= keys
    findings += r7_stale_entries(r7_keys)
    return findings, scanned


def check(findings: list[Finding]) -> list[str]:
    """One error per violation: the rules have no exceptions."""
    return [
        f"{site.path}:{site.line}: {site.rule} {site.item}: {site.detail}; {RULES[site.rule]} ({GUIDE})"
        for site in sorted(findings, key=lambda f: (f.path, f.line, f.rule))
    ]
