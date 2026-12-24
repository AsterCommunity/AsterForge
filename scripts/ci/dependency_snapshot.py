"""Share only the tracked manifest/lock edits made by forge-release sync --locked."""

import argparse
import hashlib
import os
import re
import subprocess
from pathlib import Path


def git(*args: str, patch: bytes | None = None) -> bytes:
    return subprocess.check_output(["git", "--no-pager", *args], input=patch)


def identity(digest: str, attempt: int) -> str:
    head = git("rev-parse", "HEAD").decode().strip()
    if head != os.environ["GITHUB_SHA"]:
        raise ValueError("checkout does not match the workflow SHA")
    return f"{os.environ['GITHUB_RUN_ID']}-{attempt}-{head}-{digest}"


def check_paths(patch: bytes) -> None:
    for entry in git("apply", "--numstat", "-z", "-", patch=patch).rstrip(b"\0").split(b"\0"):
        name = entry.split(b"\t", 2)[-1]
        if name not in (b"Cargo.toml", b"Cargo.lock") and not re.fullmatch(rb"crates/(?:[^/]+/)+Cargo\.toml", name):
            raise ValueError(f"unexpected sync change: {name!r}")


def save(path: Path) -> str:
    patch = git("diff", "--no-ext-diff", "--no-textconv", "--no-renames", "--full-index", "HEAD")
    snapshot = identity(hashlib.sha256(patch).hexdigest() if patch else "clean", int(os.environ["GITHUB_RUN_ATTEMPT"]))
    if patch:
        check_paths(patch)
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(patch)
    else:
        path.unlink(missing_ok=True)
    return snapshot


def restore(path: Path, snapshot: str) -> None:
    match = re.fullmatch(r"[0-9]+-([1-9][0-9]*)-[a-f0-9]{40}-(clean|[a-f0-9]{64})", snapshot)
    if not match or int(match[1]) > int(os.environ["GITHUB_RUN_ATTEMPT"]):
        raise ValueError("invalid dependency snapshot or future attempt")
    attempt, digest = int(match[1]), match[2]
    if snapshot != identity(digest, attempt):
        raise ValueError("dependency snapshot does not belong to this run and checkout")
    git("diff", "--quiet", "HEAD")
    if digest != "clean":
        patch = path.read_bytes()
        if hashlib.sha256(patch).hexdigest() != digest:
            raise ValueError("dependency snapshot digest mismatch")
        check_paths(patch)
        git("apply", "--whitespace=nowarn", "-", patch=patch)
    subprocess.run(["cargo", "metadata", "--locked", "--format-version", "1"], stdout=subprocess.DEVNULL, check=True)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--save", action="store_true")
    mode.add_argument("--restore")
    args = parser.parse_args()
    path = Path(os.environ["RUNNER_TEMP"]) / "forge-sync" / "dependencies.patch"
    if args.save:
        with Path(os.environ["GITHUB_OUTPUT"]).open("a", encoding="utf-8") as output:
            print(f"id={save(path)}", file=output)
    else:
        restore(path, args.restore)


if __name__ == "__main__":
    main()
