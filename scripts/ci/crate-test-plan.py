#!/usr/bin/env python3
"""Crate test plans (RFC 0002): guard the plans, list the CI matrix and run a set.

Each workspace crate declares its extra CI test sets in its own manifest:

    [package.metadata.aster-forge]
    exclusive-features = [["aws-lc-rs", "rust-crypto"]]

    [[package.metadata.aster-forge.test]]
    name = "aws-lc-rs-password"
    no-default-features = true
    features = ["aws-lc-rs", "password"]
    os = ["linux", "macos", "windows"]

Every crate also runs the implicit `generic` set: the MSRV check, tests and Clippy with
default features, MSRV doctests and Clippy with every compatible feature (exclusive groups
respected) and rustdoc as docs.rs builds it. A doctest run on the MSRV checks the error code
written after `compile_fail,` (rustdoc-error-codes.sh). A crate with features also runs the implicit `feature-tests`
set: `cargo test --all-targets` with no default features, with each feature on its own (the
configurations `cargo hack --each-feature` builds) and with every compatible feature together,
with `--no-fail-fast` continuing past a failure and requiring a test in each gated target. The fields
are documented in
docs/src/content/docs/rfcs/0002-crate-test-plans.md and .github/CI.md. The guard reads
`cargo metadata` only; it parses no workflow, shell or Rust source.

    crate-test-plan.py --check                        validate every plan
    crate-test-plan.py --list [--packages P...]       print the CI matrix as JSON
    crate-test-plan.py --run-batch JSON [--dry-run]   run a batched job's (package, set) pairs
    crate-test-plan.py --run P [SET...] [--dry-run]   run sets (default: all for this OS; the
                                                      others are listed on stderr)
    crate-test-plan.py --coverage-features            print the workspace coverage run's
                                                      `--features` value
"""

from __future__ import annotations

import argparse
import json
import math
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
# Cargo's rustdoc for doctest steps: it makes rustdoc check `compile_fail` error codes (#678).
DOCTEST_RUSTDOC = HERE / "rustdoc-error-codes.sh"
RFC = "RFC 0002"
GENERIC = "generic"
# Implicit feature-configuration set: every feature configuration is tested in CI.
FEATURE_TESTS = "feature-tests"
IMPLICIT = (GENERIC, FEATURE_TESTS)
RUNNERS = {"linux": "ubuntu-latest", "macos": "macos-latest", "windows": "windows-latest"}
HOST = {"linux": "linux", "darwin": "macos", "win32": "windows"}.get(sys.platform, sys.platform)
SERVICES = ("postgres", "mysql", "redis")
CHECKS = ("test", "doctest", "clippy", "doc")
# Enabling one of these features runs tests that need a service: the set must declare `services`.
SERVICE_FEATURES = {"database-container-tests", "login-backoff-redis-tests"}
FIELDS = {
    "name": str,
    "features": list,
    "no-default-features": bool,
    "all-features": bool,
    "tests": list,
    "test-args": list,
    "examples": list,
    "os": list,
    "services": list,
    "expect": str,
    "isolated": bool,
    "checks": list,
    "toolchain": str,
    "script": str,
}
DEFAULTS = {
    "features": [],
    "no-default-features": False,
    "all-features": False,
    "tests": [],
    "test-args": [],
    "examples": [],
    "os": ["linux"],
    "services": [],
    "expect": "pass",
    "isolated": False,
    "checks": ["test", "clippy", "doc"],
    "toolchain": "stable",
    "script": None,
}
SCRIPT_FIELDS = {"name", "os", "toolchain", "services", "script"}
BUILD_ONLY = ("tests", "test-args", "examples", "checks")
TOOLCHAIN = re.compile(r"stable|msrv|nightly(-\d{4}-\d{2}-\d{2})?")
SET_NAME = re.compile(r"[a-z0-9][a-z0-9-]*")
NOT_LIB = {"bin", "test", "example", "bench", "custom-build"}
# rust-crate-tests.yml has this many set steps; a job with more sets is split into numbered parts.
MAX_SETS_PER_JOB = 20
# Runner pools with a small account-wide concurrency limit (GitHub-hosted macOS: 5 jobs). All of a
# run's jobs on such an OS collapse into one batched job per toolchain, so one CI run takes one slot
# instead of one per crate; the batched job runs every (package, set) pair in one target/.
BATCHED_OS = ("macos",)
LINUX_PARALLEL_BUDGET = 20
LINUX_BATCH_MAX_MEMBERS = 4
LINUX_BATCH_MAX_SETS = 3
CACHE_JOBS = {
    "aster_forge_auth/linux",
    "aster_forge_auth/linux/msrv",
    "aster_forge_auth/windows/msrv",
    "aster_forge_cloud_files_core/linux/nightly-2026-04-12",
    "aster_forge_db/linux/part-1",
    "aster_forge_db_migration/linux/part-1",
}

# Feature-gated targets that no set runs yet. Each entry names the phase or issue adding its set;
# an entry whose target is covered (or gone) fails the guard, so this list only shrinks.
UNCOVERED: dict[tuple[str, str], str] = {}


def config(package: dict) -> dict:
    return (package.get("metadata") or {}).get("aster-forge") or {}


def expand(package: dict, features, default: bool) -> set[str]:
    """Every feature of `package` that `features` (and `default`) enable through its feature graph."""
    table = package["features"]
    pending, enabled = [*features, *(["default"] if default else [])], set()
    while pending:
        feature = pending.pop()
        if feature in table and feature not in enabled:
            enabled.add(feature)
            pending += [item for item in table[feature] if ":" not in item and "/" not in item]
    return enabled


def compatible(package: dict) -> list[str]:
    """All features that build together: each exclusive group keeps only its first member."""
    dropped = {f for group in config(package).get("exclusive-features", []) for f in group[1:]}
    return sorted(f for f in package["features"] if not expand(package, [f], False) & dropped)


def enabled(package: dict, plan: dict) -> set[str]:
    if plan["all-features"]:
        return expand(package, compatible(package), False)
    return expand(package, plan["features"], not plan["no-default-features"])


def feature_args(package: dict, plan: dict) -> list[str]:
    if plan["all-features"] and not config(package).get("exclusive-features"):
        return ["--all-features"]
    features = compatible(package) if plan["all-features"] else plan["features"]
    nd = plan["all-features"] or plan["no-default-features"]
    return [*(["--no-default-features"] if nd else []), *(["--features", ",".join(features)] if features else [])]


def lib_name(package: dict) -> str | None:
    return next((t["name"] for t in package["targets"] if not NOT_LIB & set(t["kind"])), None)


def plans(package: dict, root: Path) -> tuple[list[dict], list[str]]:
    """The package's declared sets with defaults applied, and every metadata error."""
    name, cfg, errors = package["name"], config(package), []
    groups = cfg.get("exclusive-features", [])
    if not isinstance(groups, list) or not all(
        isinstance(g, list) and len(g) >= 2 and all(isinstance(f, str) for f in g) for g in groups
    ):
        errors.append(
            f"{name}: exclusive-features must be a list of feature-name lists with two or more entries, got {groups!r}"
        )
    else:
        errors += [
            f"{name}: exclusive-features names unknown feature {f!r}"
            for g in groups
            for f in g
            if f not in package["features"]
        ]
    declared = cfg.get("test", [])
    if not isinstance(declared, list) or not all(isinstance(raw, dict) for raw in declared):
        return [], [
            *errors,
            f"{name}: test sets must be [[package.metadata.aster-forge.test]] tables, got {declared!r}",
        ]
    kinds: dict[str, set[str]] = {}  # a test and a bench may share a name
    for target in package["targets"]:
        kinds.setdefault(target["name"], set()).update(target["kind"])
    sets, seen = [], set()
    for index, raw in enumerate(declared):
        label = f"{name}/{raw.get('name', f'test set {index + 1}')}"
        problems = [f"unknown field {key!r} (fields: {', '.join(FIELDS)})" for key in raw if key not in FIELDS]
        problems += [
            f"{key} must be {'a list of strings' if kind is list else 'a ' + kind.__name__}, got {raw[key]!r}"
            for key, kind in FIELDS.items()
            if key in raw
            and (not isinstance(raw[key], kind) or (kind is list and not all(isinstance(i, str) for i in raw[key])))
        ]
        if problems:
            errors += [f"{label}: {problem}" for problem in problems]
            continue
        plan = {**DEFAULTS, **raw}
        problems += set_problems(package, raw, plan, kinds, root)
        if raw.get("name") in seen:
            problems.append("duplicate set name; names must be unique within the package")
        seen.add(raw.get("name"))
        errors += [f"{label}: {problem}" for problem in problems]
        if not problems:
            sets.append(plan)
    return sets, errors


def set_problems(package: dict, raw: dict, plan: dict, kinds: dict, root: Path) -> list[str]:
    problems = []
    if not isinstance(raw.get("name"), str) or not SET_NAME.fullmatch(raw["name"]) or raw["name"] in IMPLICIT:
        problems.append(f"name must match [a-z0-9][a-z0-9-]* and not be one of {', '.join(IMPLICIT)}")
    problems += [f"unknown os {o!r} (one of {', '.join(RUNNERS)})" for o in plan["os"] if o not in RUNNERS]
    problems += [f"unknown service {s!r} (one of {', '.join(SERVICES)})" for s in plan["services"] if s not in SERVICES]
    problems += [f"unknown check {c!r} (one of {', '.join(CHECKS)})" for c in plan["checks"] if c not in CHECKS]
    problems += [f"unknown feature {f!r}" for f in plan["features"] if f not in package["features"]]
    problems += [
        f"tests names {t!r}, which is not a test target (or lib)"
        for t in plan["tests"]
        if not ("test" in kinds.get(t, ()) or (t == "lib" and lib_name(package)))
    ]
    problems += [
        f"examples names {e!r}, which is not an example target"
        for e in plan["examples"]
        if "example" not in kinds.get(e, ())
    ]
    if not plan["os"] or not plan["checks"]:
        problems.append("os and checks must not be empty")
    if plan["services"] and plan["os"] != ["linux"]:
        problems.append('services run in Linux containers; set os = ["linux"]')
    if plan["expect"] not in ("pass", "compile-error"):
        problems.append(f"expect must be 'pass' or 'compile-error', got {plan['expect']!r}")
    if not TOOLCHAIN.fullmatch(plan["toolchain"]):
        problems.append(f"toolchain must be stable, msrv, nightly or nightly-YYYY-MM-DD, got {plan['toolchain']!r}")
    elif plan["toolchain"] == "msrv" and not package.get("rust_version"):
        problems.append("toolchain msrv needs the package's rust-version")
    if plan["all-features"] and (plan["features"] or plan["no-default-features"]):
        problems.append("all-features excludes features and no-default-features")
    if plan["script"] is not None:
        if extra := sorted(set(raw) - SCRIPT_FIELDS):
            problems.append(f"script sets take only {', '.join(sorted(SCRIPT_FIELDS))}; remove {', '.join(extra)}")
        script = (root / plan["script"]).resolve()
        if not script.is_file() or not script.is_relative_to(root.resolve()):
            problems.append(f"script {plan['script']!r} does not exist in the repository")
    elif plan["expect"] == "compile-error" or plan["isolated"]:
        if extra := [key for key in BUILD_ONLY if key in raw]:
            problems.append(f"compile-error and isolated sets only build; remove {', '.join(extra)}")
    if (needs := sorted(enabled(package, plan) & SERVICE_FEATURES)) and not plan["services"]:
        problems.append(f"enables service-requiring {', '.join(needs)} without services")
    return problems


def implicit() -> list[dict]:
    """The generic set's default-feature tests and Clippy, and its all-compatible-features Clippy."""
    return [{**DEFAULTS, "checks": ["test", "clippy"]}, {**DEFAULTS, "all-features": True, "checks": ["clippy"]}]


def conflicts(package: dict, on: set[str]) -> bool:
    """Whether `on` enables two members of one exclusive group, a combination that must not build."""
    return any(len(on & set(group)) > 1 for group in config(package).get("exclusive-features", []))


def feature_configs(package: dict) -> list[dict]:
    """The configurations of the implicit feature set, as plans: no default features, then each
    feature on its own, as `cargo hack --each-feature` builds them, and every compatible feature
    together. A configuration enabling exactly what an earlier one (or the default build, which
    the generic set covers) enables is skipped, and so is one an exclusive group forbids."""
    # `default` is a feature too (`cfg(feature = "default")`), so a build with the defaults and one
    # enabling the same features without it are different configurations.
    seen, configs = [expand(package, [], True)], []
    candidates = [[], *([f] for f in sorted(package["features"]) if f != "default")]
    for features in candidates:
        plan = {**DEFAULTS, "no-default-features": True, "features": features}
        on = enabled(package, plan)
        if on not in seen and not conflicts(package, on):
            seen.append(on)
            configs.append(plan)
    compat = {**DEFAULTS, "all-features": True}
    if enabled(package, compat) not in seen:
        configs.append(compat)
    return configs


def feature_steps(package: dict) -> list[dict]:
    """`cargo test` for each feature configuration. A run must run a test in each feature-gated
    target the configuration builds, as every set's must (RFC 0002)."""
    return [
        cargo(
            "stable",
            "test",
            package,
            ["--all-targets", *feature_args(package, plan), "--no-fail-fast"],
            features=" ".join(feature_args(package, plan)),
            count=gated_tests(package, plan),
        )
        for plan in feature_configs(package)
    ]


def gated_tests(package: dict, plan: dict) -> list[str]:
    """The feature-gated test targets a set's features build. Without `tests`, the run checks that
    each of them ran a test, so a target the guard counts as covered can't pass empty."""
    on = enabled(package, plan)
    return [
        t["name"]
        for t in package["targets"]
        if "test" in t["kind"] and t.get("required-features") and set(t["required-features"]) <= on
    ]


def covers(package: dict, plan: dict, target: dict) -> bool:
    if plan["script"] or plan["expect"] != "pass" or plan["isolated"]:
        return False
    if not set(target["required-features"]) <= enabled(package, plan):
        return False
    name, kind = target["name"], target["kind"][0]
    built = "clippy" in plan["checks"] or ("test" in plan["checks"] and not plan["tests"])
    if kind == "test":
        return "test" in plan["checks"] and (not plan["tests"] or name in plan["tests"])
    return built or ("test" in plan["checks"] and name in plan["examples"])  # examples run with the tests


def guard(packages: list[dict], root: Path, uncovered: dict | None = None) -> list[str]:
    """Every plan error, uncovered feature-gated target and stale UNCOVERED entry."""
    uncovered, errors, excused = UNCOVERED if uncovered is None else uncovered, [], set()
    for package in sorted(packages, key=lambda p: p["name"]):
        sets, problems = plans(package, root)
        errors += problems
        for target in package["targets"]:
            kind = target["kind"][0]
            if not target.get("required-features") or kind not in ("test", "bench", "example"):
                continue
            key = (package["name"], target["name"])
            if any(covers(package, plan, target) for plan in [*implicit(), *sets]):
                continue
            if key in uncovered:
                excused.add(key)
                continue
            errors.append(
                f"{package['name']}: {kind} target {target['name']} needs features "
                f"{target['required-features']}, but no test set enables them and runs it; declare a "
                f"[[package.metadata.aster-forge.test]] set ({RFC})"
            )
    errors += [
        f"{name} -> {target}: UNCOVERED entry no longer needed ({reason}); delete it from scripts/ci/crate-test-plan.py"
        for (name, target), reason in sorted(uncovered.items())
        if (name, target) not in excused
    ]
    return errors


def coverage_features(packages: list[dict], root: Path) -> list[str]:
    """`<crate>/<feature>` for the features of every declared set that runs tests on Linux without
    service containers, the workspace coverage run's selection. Features an exclusive group drops
    are left out, so the workspace-wide build stays buildable. The implicit feature sets don't
    count: they enable each feature alone, including those whose tests start containers without a
    `services` set naming them (such as aster_forge_test's), and one coverage runner starting every
    suite's database containers is the memory exhaustion of #288. Service sets run in the crate
    tests only."""
    selected = set()
    for package in packages:
        allowed = set(compatible(package)) - {"default"}
        for plan in plans(package, root)[0]:
            if (
                plan["services"]
                or plan["script"]
                or plan["isolated"]
                or plan["expect"] != "pass"
                or "test" not in plan["checks"]
                or "linux" not in plan["os"]
            ):
                continue
            features = allowed if plan["all-features"] else set(plan["features"]) & allowed
            selected |= {f"{package['name']}/{feature}" for feature in features}
    return sorted(selected)


def toolchain(package: dict, plan: dict) -> str:
    return package["rust_version"] if plan["toolchain"] == "msrv" else plan["toolchain"]


def matrix(packages: list[dict], root: Path) -> list[dict]:
    """Group sets in declaration order by package, OS and toolchain before splitting.

    `msrv` is the extra toolchain the generic set's MSRV check needs; `services` is the union of
    the sets' services (only Linux sets may have any). The implicit `feature-tests` set follows
    `generic` when the crate has a configuration.
    """
    jobs: dict[tuple, dict] = {}
    for package in sorted(packages, key=lambda p: p["name"]):
        generic = {**DEFAULTS, "name": GENERIC, "checks": ["test", "clippy"]}
        implicit_sets = [generic]
        if feature_configs(package):
            implicit_sets.append({**DEFAULTS, "name": FEATURE_TESTS, "checks": ["test"]})
        for plan in [*implicit_sets, *plans(package, root)[0]]:
            tc = toolchain(package, plan)
            clippy = "clippy" in plan["checks"] and not (plan["script"] or plan["isolated"] or plan["expect"] != "pass")
            for os_name in plan["os"]:
                job = jobs.setdefault(
                    (package["name"], os_name, tc),
                    {
                        "name": "/".join([package["name"], os_name, *([] if tc == "stable" else [plan["toolchain"]])]),
                        "package": package["name"],
                        "os": os_name,
                        "runner": RUNNERS[os_name],
                        "toolchain": tc,
                        "msrv": "",
                        "components": "",
                        "services": [],
                        "sets": [],
                    },
                )
                job["sets"].append(plan["name"])
                job["services"] = sorted({*job["services"], *plan["services"]})
                if clippy:
                    job["components"] = "clippy"
                if plan["name"] == GENERIC:
                    job["msrv"] = package.get("rust_version") or ""
    return [part for job in jobs.values() for part in split(job)]


def split(job: dict) -> list[dict]:
    """A job with more sets than the workflow has set steps, as numbered parts in set order.

    Each part is a job of its own (`<name>/part-<n>`) with the job's toolchain, components and
    services; only the part that runs `generic` installs the extra MSRV toolchain.
    """
    sets = job["sets"]
    if len(sets) <= MAX_SETS_PER_JOB:
        return [job]
    if sets[:2] == [GENERIC, FEATURE_TESTS]:
        count = math.ceil(len(sets) / MAX_SETS_PER_JOB)
        remaining_parts = count - 1
        width = math.ceil((len(sets) - 2) / remaining_parts)
        chunks = [sets[:2], *(sets[start : start + width] for start in range(2, len(sets), width))]
    else:
        chunks = [sets[start : start + MAX_SETS_PER_JOB] for start in range(0, len(sets), MAX_SETS_PER_JOB)]
    return [
        {**job, "name": f"{job['name']}/part-{index}", "sets": chunk, "msrv": job["msrv"] if GENERIC in chunk else ""}
        for index, chunk in enumerate(chunks, start=1)
    ]


def linux_batches(members: list[dict]) -> list[list[dict]]:
    """Balance set counts without assigning a fifth job to a light batch."""
    batches = [[] for _ in range(math.ceil(len(members) / LINUX_BATCH_MAX_MEMBERS))]
    for member in members:
        available = (batch for batch in batches if len(batch) < LINUX_BATCH_MAX_MEMBERS)
        lightest = min(available, key=lambda batch: sum(len(job["sets"]) for job in batch))
        lightest.append(member)
    return batches


def batched(jobs: list[dict]) -> list[dict]:
    """Batch scarce runners and short Linux jobs when the Linux matrix exceeds one wave."""
    result: list[dict] = []
    groups: dict[tuple[str, str, str], list[dict]] = {}
    compact_linux = sum(job["os"] == "linux" for job in jobs) > LINUX_PARALLEL_BUDGET
    for job in jobs:
        if job["os"] in BATCHED_OS:
            groups.setdefault((job["os"], job["toolchain"], ""), []).append(job)
        elif (
            compact_linux
            and job["os"] == "linux"
            and job["toolchain"] == "stable"
            and not job["services"]
            and job["name"] not in CACHE_JOBS
            and len(job["sets"]) <= LINUX_BATCH_MAX_SETS
        ):
            groups.setdefault((job["os"], job["toolchain"], job["msrv"]), []).append(job)
        elif len(job["sets"]) > MAX_SETS_PER_JOB:
            batch = [{"package": job["package"], "set": name} for name in job["sets"]]
            result.append({**job, "sets": [], "batch": batch})
        else:
            result.append({**job, "batch": []})
    linux_index = 0
    for (os_name, tc, _), members in groups.items():
        msrv = sorted({job["msrv"] for job in members} - {""})
        if len(msrv) > 1:
            raise SystemExit(
                f"error: the batched {os_name} jobs need MSRV toolchains {', '.join(msrv)}; "
                "rust-crate-tests.yml installs one extra toolchain per job"
            )
        member_groups = linux_batches(members) if os_name == "linux" else [members]
        for batch_members in member_groups:
            if os_name == "linux":
                if len(batch_members) == 1:
                    result.append({**batch_members[0], "batch": []})
                    continue
                linux_index += 1
                suffix = f"/{tc}/{linux_index}"
            else:
                label = "/".join(batch_members[0]["name"].split("/")[2:]) or "stable"
                suffix = "" if label == "stable" else f"/{label}"
            result.append(
                {
                    "name": f"batch/{os_name}{suffix}",
                    "package": "",
                    "os": os_name,
                    "runner": RUNNERS[os_name],
                    "toolchain": tc,
                    "msrv": msrv[0] if msrv else "",
                    "components": "clippy" if any(job["components"] for job in batch_members) else "",
                    "services": [],
                    "sets": [],
                    "batch": [
                        {"package": job["package"], "set": name} for job in batch_members for name in job["sets"]
                    ],
                }
            )
    return result


def run_batch(pairs: list[dict], by_name: dict, root: Path, dry_run: bool) -> int:
    """Run every (package, set) pair, continuing after a failure; fail if any pair failed."""
    in_actions = os.environ.get("GITHUB_ACTIONS") == "true"
    unknown = sorted({pair["package"] for pair in pairs} - set(by_name))
    if unknown:
        print(f"error: not workspace members: {', '.join(unknown)}", file=sys.stderr)
        return 1
    failed = []
    for pair in pairs:
        label = f"{pair['package']}/{pair['set']}"
        print(f"::group::{label}" if in_actions else f"== {label}", flush=True)
        code = run(by_name[pair["package"]], [pair["set"]], root, dry_run)
        if in_actions:
            print("::endgroup::", flush=True)
        if code:
            failed.append(label)
            if in_actions:
                print(f"::error title=Crate test set failed::{label}", flush=True)
    if summary := os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(summary, "a", encoding="utf-8") as out:
            out.write("| Set | Result |\n| --- | --- |\n")
            for pair in pairs:
                label = f"{pair['package']}/{pair['set']}"
                out.write(f"| `{label}` | {'failed' if label in failed else 'passed'} |\n")
    if failed:
        print(f"error: {len(failed)} of {len(pairs)} batched set(s) failed: {', '.join(failed)}", file=sys.stderr)
        return 1
    return 0


def cargo(tc: str, command: str, package: dict, args: list[str], **step) -> dict:
    return {"argv": ["cargo", f"+{tc}", command, "--locked", "-p", package["name"], *args], **step}


def doctests(tc: str, package: dict, features: list[str]) -> dict:
    """`cargo test --doc`; on the crate's MSRV, rustdoc also checks the error code after each
    `compile_fail,` (#678).

    A release rustdoc does not check the code (only a nightly build does) and passes a
    `compile_fail` doctest on any compile error; the wrapper makes it
    check the code for this crate. Only the pinned MSRV checks: codes move between releases
    (1.94 folded E0412, a missing type, into E0425). Windows has no `sh` for the
    wrapper; the Linux jobs check the codes.
    """
    checked = tc == package.get("rust_version") and HOST != "windows"
    # RUSTC_BOOTSTRAP names a crate as rustc does: the library target's name (`[lib] name`, or
    # the package name with `-` as `_`), never the package name.
    env = {"RUSTDOC": str(DOCTEST_RUSTDOC), "ASTER_FORGE_DOCTEST_CRATE": lib_name(package)} if checked else {}
    return cargo(tc, "test", package, [*features, "--doc"], **({"env": env} if env else {}))


def generic_steps(package: dict) -> list[dict]:
    compat = feature_args(package, {**DEFAULTS, "all-features": True})
    msrv = package.get("rust_version")
    steps = [cargo(msrv, "check", package, ["--all-targets"])] if msrv else []
    steps += [
        cargo("stable", "test", package, ["--all-targets"], count=gated_tests(package, DEFAULTS)),
        # Only a library has doctests; `cargo test --doc` refuses a crate without one.
        *([doctests(msrv or "stable", package, compat)] if lib_name(package) else []),
        cargo("stable", "clippy", package, ["--all-targets", "--", "-D", "warnings"]),
        cargo("stable", "clippy", package, ["--all-targets", *compat, "--", "-D", "warnings"]),
    ]
    target = (((package.get("metadata") or {}).get("docs") or {}).get("rs") or {}).get("default-target")
    if target:
        steps.append({"argv": ["rustup", "target", "add", "--toolchain", "stable", target]})
    return [
        *steps,
        {"argv": [sys.executable, str(HERE / "docs-rs-rustdoc.py"), "--toolchain", "stable", package["name"]]},
    ]


def steps(package: dict, plan: dict, root: Path, consumer: Path) -> list[dict]:
    """The commands one declared set runs, in order."""
    tc, features = toolchain(package, plan), feature_args(package, plan)
    if plan["script"]:
        script = root / plan["script"]
        interpreter = [sys.executable] if script.suffix == ".py" else ["bash"]
        return [{"argv": [*interpreter, str(script), package["name"]], "env": {"RUSTUP_TOOLCHAIN": tc}}]
    expect = "fail" if plan["expect"] == "compile-error" else "pass"
    if plan["isolated"]:
        # Shares the workspace's build directory, as the consumer resolves the same locked versions.
        target = os.environ.get("CARGO_TARGET_DIR", str(root / "target"))
        return [
            {
                "argv": ["cargo", f"+{tc}", "check", "--manifest-path", str(consumer / "Cargo.toml")],
                "expect": expect,
                "env": {"CARGO_TARGET_DIR": target},
            }
        ]
    if expect == "fail":
        return [cargo(tc, "check", package, features, expect="fail")]
    run = []
    if "test" in plan["checks"]:
        targets = [arg for t in plan["tests"] for arg in (["--lib"] if t == "lib" else ["--test", t])] or [
            "--all-targets"
        ]
        args = ["--", *plan["test-args"]] if plan["test-args"] else []
        # Listed targets, or without `tests` every feature-gated target built, must each run a test;
        # a name filter over all targets must run at least one.
        count = plan["tests"] or gated_tests(package, plan)
        run.append(
            cargo(
                tc,
                "test",
                package,
                [*features, "--no-fail-fast", *targets, *args],
                count=count,
                any=bool(plan["test-args"]) and not plan["tests"],
            )
        )
        run += [cargo(tc, "run", package, [*features, "--example", e]) for e in plan["examples"]]
    if "doctest" in plan["checks"]:
        run.append(doctests(tc, package, features))
    if "clippy" in plan["checks"]:
        run.append(cargo(tc, "clippy", package, [*features, "--all-targets", "--", "-D", "warnings"]))
    if "doc" in plan["checks"]:
        run.append(cargo(tc, "doc", package, [*features, "--no-deps"], env={"RUSTDOCFLAGS": "-D warnings"}))
    return run


def write_consumer(package: dict, plan: dict, root: Path, directory: Path) -> None:
    """A standalone crate depending on `package` alone, so workspace feature unification can't hide gaps."""
    features = compatible(package) if plan["all-features"] else plan["features"]
    default = not (plan["all-features"] or plan["no-default-features"])
    path = json.dumps(str(Path(package["manifest_path"]).parent))
    (directory / "src").mkdir(parents=True, exist_ok=True)
    (directory / "src/lib.rs").write_text("")
    (directory / "Cargo.toml").write_text(
        '[workspace]\n[package]\nname = "isolated-consumer"\nversion = "0.0.0"\nedition = "2024"\npublish = false\n'
        f"[dependencies]\n{package['name']} = {{ path = {path}, default-features = {str(default).lower()}, "
        f"features = {json.dumps(features)} }}\n"
    )
    if (root / "Cargo.lock").is_file():  # resolve the versions the workspace locks
        shutil.copy(root / "Cargo.lock", directory / "Cargo.lock")


def passed_per_target(output: str) -> dict[str, int]:
    """Tests passed per target source file (`src/lib.rs`, `tests/x.rs`), from cargo's `Running`
    lines and libtest's result lines. Source paths stay distinct where binary names may not."""
    passed, current = {}, None
    for line in re.sub(r"\x1b\[[0-9;]*m", "", output).splitlines():  # CI sets CARGO_TERM_COLOR=always
        if running := re.match(r"\s*Running (?:unittests )?(\S+) \(.+\)\s*$", line):
            current = running[1].replace("\\", "/")
        elif (result := re.match(r"test result: \w+\. (\d+) passed", line)) and current:
            passed[current] = passed.get(current, 0) + int(result[1])
    return passed


def source(package: dict, name: str) -> str:
    """A listed target's source file relative to the package, as cargo's `Running` line shows it."""
    kind = "lib" if name == "lib" else "test"
    target = next(
        t
        for t in package["targets"]
        if (kind == "lib" and not NOT_LIB & set(t["kind"]))
        or (kind == "test" and t["name"] == name and "test" in t["kind"])
    )
    return Path(target["src_path"]).relative_to(Path(package["manifest_path"]).parent).as_posix()


def execute(step: dict, package: dict, root: Path) -> str | None:
    """Run one step; return why it failed, or None."""
    print(f"::group::{' '.join(step['argv'])}", flush=True)
    lines = []
    with subprocess.Popen(
        step["argv"],
        cwd=root,
        env={**os.environ, **step.get("env", {})},
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        encoding="utf-8",
        errors="replace",
    ) as process:
        for line in process.stdout:
            print(line, end="", flush=True)
            lines.append(line)
    print("::endgroup::", flush=True)
    output = "".join(lines)
    if step.get("expect") == "fail":
        if process.returncode == 0:
            return "expected a compile error, but it built"
        return None if "could not compile" in output else "failed without a compile error"
    if process.returncode:
        return f"exited with {process.returncode}"
    passed = passed_per_target(output)
    if step.get("any") and not sum(passed.values()):
        return "no test ran; the test-args filter must select at least one test"
    empty = [t for t in step.get("count", []) if not passed.get(source(package, t))]
    return f"no test ran in {', '.join(empty)}; a listed target must run at least one test" if empty else None


def docker_ready() -> bool:
    return (
        shutil.which("docker") is not None
        and subprocess.run(["docker", "info"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode == 0
    )


def dry_run_line(step: dict, root: Path, consumer: Path | None = None) -> str:
    """A step as a shell line: `!` marks a command that must fail; paths relative to the workspace."""
    command = " ".join(["python3" if a == sys.executable else a for a in step["argv"]]).replace(f"{root}{os.sep}", "")
    if consumer is not None:
        command = command.replace(str(consumer), "<isolated-consumer>")
    return ("! " if step.get("expect") == "fail" else "") + command


def run_feature_set(package: dict, root: Path, dry_run: bool) -> int:
    """Run every feature configuration, continuing after a failure, and list the failing ones."""
    name, in_actions = package["name"], os.environ.get("GITHUB_ACTIONS") == "true"
    configurations = feature_steps(package)
    if dry_run:
        print("\n".join(dry_run_line(step, root) for step in configurations))
        return 0
    failed = []
    for step in configurations:
        if problem := execute(step, package, root):
            failed.append(step["features"])
            print(f"error: {name} {step['features']}: {' '.join(step['argv'])}: {problem}", file=sys.stderr)
            if in_actions:
                print(f"::error title=Feature configuration failed::{name} {step['features']}", flush=True)
    if summary := os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(summary, "a", encoding="utf-8") as out:
            out.write(f"| `{name}` feature tests | Result |\n| --- | --- |\n")
            for step in configurations:
                out.write(f"| `{step['features']}` | {'failed' if step['features'] in failed else 'passed'} |\n")
    if failed:
        print(
            f"error: {len(failed)} of {len(configurations)} feature configuration(s) of {name} failed: "
            + "; ".join(failed),
            file=sys.stderr,
        )
        return 1
    return 0


def run(package: dict, names: list[str], root: Path, dry_run: bool) -> int:
    sets, errors = plans(package, root)
    by_name = {plan["name"]: plan for plan in sets}
    if errors or (unknown := [n for n in names if n not in IMPLICIT and n not in by_name]):
        print("\n".join(errors or [f"{package['name']}: no test set named {', '.join(unknown)}"]), file=sys.stderr)
        return 1
    if not names:
        implicit_sets = [GENERIC, *([FEATURE_TESTS] if feature_configs(package) else [])]
        names = [*implicit_sets, *(p["name"] for p in sets if HOST in p["os"])]
        # A run without set names covers this host's sets only; say which declared sets it left
        # out, so a local run is never read as the whole plan. Naming a set runs it here.
        for skipped in (p for p in sets if HOST not in p["os"]):
            print(
                f"note: {package['name']}/{skipped['name']} not run: its os is "
                f"{', '.join(skipped['os'])}, this host is {HOST}; name it to run it here",
                file=sys.stderr,
            )
    for name in names:
        if name == FEATURE_TESTS:
            if code := run_feature_set(package, root, dry_run):
                return code
            continue
        plan = by_name.get(name)
        if plan and plan["services"] and not dry_run and not docker_ready():
            print(
                f"error: {package['name']}/{name} needs {', '.join(plan['services'])}, but Docker is unavailable",
                file=sys.stderr,
            )
            return 1
        with tempfile.TemporaryDirectory(prefix="isolated-consumer-") as directory:
            consumer = Path(directory)
            if plan and plan["isolated"]:
                write_consumer(package, plan, root, consumer)
            for step in generic_steps(package) if plan is None else steps(package, plan, root, consumer):
                if dry_run:
                    print(dry_run_line(step, root, consumer))
                elif problem := execute(step, package, root):
                    print(f"error: {package['name']}/{name}: {' '.join(step['argv'])}: {problem}", file=sys.stderr)
                    return 1
    return 0


def workspace(manifest_path: str | None) -> tuple[list[dict], Path]:
    command = ["cargo", "metadata", "--format-version", "1", "--no-deps"]
    if manifest_path:
        command += ["--manifest-path", manifest_path]
    metadata = json.loads(subprocess.run(command, check=True, capture_output=True, text=True).stdout)
    members = set(metadata["workspace_members"])
    return [p for p in metadata["packages"] if p["id"] in members], Path(metadata["workspace_root"])


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--check", action="store_true", help="validate every plan")
    mode.add_argument("--list", action="store_true", help="print the CI matrix as JSON")
    mode.add_argument("--run", nargs="+", metavar=("PACKAGE", "SET"), help="run sets of one package")
    mode.add_argument("--run-batch", metavar="JSON", help="run a batched job's (package, set) pairs")
    mode.add_argument(
        "--coverage-features", action="store_true", help="print the --features value of the workspace coverage run"
    )
    parser.add_argument("--packages", nargs="*", help="--list only these packages")
    parser.add_argument("--dry-run", action="store_true", help="--run, --run-batch: print the commands only")
    parser.add_argument("--manifest-path")
    args = parser.parse_args(argv)
    packages, root = workspace(args.manifest_path)
    by_name = {p["name"]: p for p in packages}
    if args.coverage_features:
        print(",".join(coverage_features(packages, root)))
        return 0
    if args.run:
        if args.run[0] not in by_name:
            parser.error(f"not a workspace member: {args.run[0]}")
        return run(by_name[args.run[0]], args.run[1:], root, args.dry_run)
    if args.run_batch is not None:
        return run_batch(json.loads(args.run_batch), by_name, root, args.dry_run)
    errors = guard(packages, root)
    for error in errors:
        print(f"error: {error}", file=sys.stderr)
    if errors:
        print(f"{len(errors)} crate test plan error(s); see {RFC}", file=sys.stderr)
        return 1
    if args.check:
        print(f"crate test plans: {len(packages)} crates follow {RFC} ({len(UNCOVERED)} TODO targets left)")
        return 0
    if unknown := sorted(set(args.packages or []) - set(by_name)):
        parser.error(f"not workspace members: {', '.join(unknown)}")
    selected = [by_name[n] for n in args.packages] if args.packages is not None else packages
    jobs = batched(matrix(selected, root))
    for job in jobs:
        job["cache"] = job["name"] in CACHE_JOBS
    print(json.dumps(jobs, separators=(",", ":")))
    return 0


if __name__ == "__main__":
    sys.exit(main())
