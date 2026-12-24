"""Exercise the snapshot with real Git patches and offline Cargo resolution."""

import hashlib
import subprocess
from pathlib import Path

import dependency_snapshot as snapshot
import pytest


@pytest.fixture
def checkout(tmp_path, monkeypatch):
    monkeypatch.chdir(tmp_path)
    monkeypatch.setenv("CARGO_NET_OFFLINE", "true")
    monkeypatch.setenv("GITHUB_RUN_ID", "42")
    monkeypatch.setenv("GITHUB_RUN_ATTEMPT", "1")
    crate = Path("crates/probe")
    (crate / "src").mkdir(parents=True)
    (crate / "src/lib.rs").touch()
    (crate / "Cargo.toml").write_text('[package]\nname = "probe"\nversion = "1.0.0"\nedition = "2021"\n')
    Path("Cargo.toml").write_text('[workspace]\nmembers = ["crates/probe"]\nresolver = "2"\n')
    subprocess.run(["cargo", "generate-lockfile", "--offline"], check=True)
    git = snapshot.git
    git("init", "-q")
    git("add", "Cargo.toml", "Cargo.lock", "crates")
    tree = git("write-tree").decode().strip()
    monkeypatch.setenv("GITHUB_SHA", tree)

    def fixture_git(*args, **kwargs):
        return git(*(tree if value == "HEAD" else value for value in args), **kwargs)

    monkeypatch.setattr(snapshot, "git", fixture_git)
    return tmp_path / "forge-sync/dependencies.patch"


def test_clean_snapshot_needs_no_artifact(checkout):
    checkout.parent.mkdir()
    checkout.write_bytes(b"stale")
    identifier = snapshot.save(checkout)
    assert identifier.endswith("-clean")
    assert not checkout.exists()
    snapshot.restore(checkout, identifier)


def test_patch_round_trip_on_a_later_attempt(checkout, monkeypatch):
    files = [Path("Cargo.toml"), Path("crates/probe/Cargo.toml"), Path("Cargo.lock")]
    original = {path: path.read_bytes() for path in files}
    for path, content in original.items():
        path.write_bytes(content.replace(b"1.0.0", b"1.0.1") + b"\n")
    expected = [path.read_bytes() for path in files]
    identifier = snapshot.save(checkout)
    tree = snapshot.git("rev-parse", "HEAD").decode().strip()
    assert identifier == f"42-1-{tree}-{hashlib.sha256(checkout.read_bytes()).hexdigest()}"
    for path, content in original.items():
        path.write_bytes(content)
    monkeypatch.setenv("GITHUB_RUN_ATTEMPT", "2")
    snapshot.restore(checkout, identifier)
    assert [path.read_bytes() for path in files] == expected


def test_stale_lock_is_not_regenerated(checkout):
    manifest = Path("crates/probe/Cargo.toml")
    original = manifest.read_bytes()
    lock = Path("Cargo.lock").read_bytes()
    manifest.write_bytes(original.replace(b"1.0.0", b"1.0.1"))
    identifier = snapshot.save(checkout)
    manifest.write_bytes(original)
    with pytest.raises(subprocess.CalledProcessError) as failure:
        snapshot.restore(checkout, identifier)
    assert failure.value.cmd[:3] == ["cargo", "metadata", "--locked"]
    assert Path("Cargo.lock").read_bytes() == lock


def test_snapshot_rejects_out_of_scope_edits_at_both_ends(checkout):
    source = Path("crates/probe/src/lib.rs")
    source.write_text("pub fn unexpected() {}\n")
    with pytest.raises(ValueError, match="unexpected sync change"):
        snapshot.save(checkout)
    patch = snapshot.git("diff", "HEAD")
    source.write_bytes(b"")
    checkout.parent.mkdir()
    checkout.write_bytes(patch)
    with pytest.raises(ValueError, match="unexpected sync change"):
        snapshot.restore(checkout, snapshot.identity(hashlib.sha256(patch).hexdigest(), 1))
    assert not source.read_bytes()


def test_missing_corrupt_and_dirty_consumers_fail_before_applying(checkout):
    identifier = snapshot.identity("0" * 64, 1)
    with pytest.raises(FileNotFoundError):
        snapshot.restore(checkout, identifier)
    checkout.parent.mkdir()
    checkout.write_bytes(b"changed")
    with pytest.raises(ValueError, match="digest mismatch"):
        snapshot.restore(checkout, identifier)
    Path("crates/probe/src/lib.rs").write_bytes(b"dirty")
    with pytest.raises(subprocess.CalledProcessError) as failure:
        snapshot.restore(checkout, identifier)
    assert "--quiet" in failure.value.cmd


def test_identity_is_bound_to_run_attempt_and_actual_checkout(checkout, monkeypatch):
    identifier = snapshot.save(checkout)
    for wrong in (
        "",
        "bad",
        identifier.replace("clean", "bad"),
        identifier.replace("42-1-", "42-0-"),
        snapshot.identity("clean", 2),
    ):
        with pytest.raises(ValueError, match="invalid dependency snapshot"):
            snapshot.restore(checkout, wrong)
    for wrong in (identifier.replace("42-1-", "43-1-"), f"42-1-{'b' * 40}-clean"):
        with pytest.raises(ValueError, match="run and checkout"):
            snapshot.restore(checkout, wrong)
    monkeypatch.setenv("GITHUB_SHA", "b" * 40)
    with pytest.raises(ValueError, match="workflow SHA"):
        snapshot.restore(checkout, identifier)
