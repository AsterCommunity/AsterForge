"""Unit tests for public-api-count.py (#691)."""

import importlib.util
import subprocess
from collections import Counter
from pathlib import Path

import pytest

HERE = Path(__file__).resolve().parent

spec = importlib.util.spec_from_file_location("public_api_count", HERE / "public-api-count.py")
script = importlib.util.module_from_spec(spec)
spec.loader.exec_module(script)


def impl(items, trait=None, synthetic=False, blanket=None):
    return {"inner": {"impl": {"items": items, "trait": trait, "is_synthetic": synthetic, "blanket_impl": blanket}}}


def item(inner, visibility="public"):
    return {"visibility": visibility, "inner": inner}


# A crate `c` with a root enum `E` (two variants), a struct `m::S` with an inherent impl (a public
# method, a private method, a public associated constant), a trait impl, a synthetic impl and a
# blanket impl, a public trait `m::T` with two items, a function and an item of another crate.
DOC = {
    "format_version": script.FORMAT_VERSION,
    "paths": {
        "1": {"crate_id": 0, "kind": "enum", "path": ["c", "E"]},
        "2": {"crate_id": 0, "kind": "variant", "path": ["c", "E", "A"]},
        "3": {"crate_id": 0, "kind": "variant", "path": ["c", "E", "B"]},
        "4": {"crate_id": 0, "kind": "struct", "path": ["c", "m", "S"]},
        "5": {"crate_id": 0, "kind": "trait", "path": ["c", "m", "T"]},
        "6": {"crate_id": 0, "kind": "function", "path": ["c", "m", "deep", "f"]},
        "7": {"crate_id": 0, "kind": "module", "path": ["c", "m"]},
        "8": {"crate_id": 1, "kind": "struct", "path": ["std", "String"]},
        # Re-exported at the root from the private module `shared`: no `["c", "shared"]` module.
        "9": {"crate_id": 0, "kind": "struct", "path": ["c", "shared", "Id"]},
        "10": {"crate_id": 0, "kind": "macro", "path": ["c", "log"]},
        "11": {"crate_id": 0, "kind": "proc_derive", "path": ["c", "Derive"]},
        "12": {"crate_id": 0, "kind": "proc_attribute", "path": ["c", "m", "attr"]},
        "13": {"crate_id": 0, "kind": "static", "path": ["c", "m", "GLOBAL"]},
    },
    "index": {
        "1": item({"enum": {"impls": []}}),
        "4": item({"struct": {"impls": [10, 11, 12, 13]}}),
        "5": item({"trait": {"items": [30, 31]}}),
        "10": impl([20, 21, 22]),
        "11": impl([23], trait={"path": "Clone"}),
        "12": impl([24], synthetic=True),
        "13": impl([25], blanket={"generic": "T"}),
        "20": item({"function": {}}),
        "21": item({"function": {}}, visibility="default"),
        "22": item({"assoc_const": {}}),
        "23": item({"function": {}}),
        "24": item({"function": {}}),
        "25": item({"function": {}}),
    },
}


def test_counts_public_paths_and_associated_items_by_module():
    assert script.count(DOC) == Counter(
        {
            ("(root)", "enums"): 1,
            ("(root)", "variants"): 2,
            ("(root)", "structs"): 1,
            ("(root)", "macros"): 1,
            ("(root)", "derive macros"): 1,
            ("m", "attribute macros"): 1,
            ("m", "statics"): 1,
            ("m", "structs"): 1,
            ("m", "traits"): 1,
            ("m", "functions"): 1,
            ("m", "inherent methods"): 1,
            ("m", "inherent constants"): 1,
            ("m", "trait items"): 2,
        }
    )


def test_the_table_without_a_base_lists_counts():
    report = script.table("c", script.count(DOC))
    assert "| variants | 2 |" in report
    # Columns: structs, enums, traits, functions, statics, macros, derive macros, attribute macros,
    # variants, inherent methods, inherent constants, trait items.
    assert "| `(root)` | 1 | 1 | 0 | 0 | 0 | 1 | 1 | 0 | 2 | 0 | 0 | 0 |" in report
    assert "| `m` | 1 | 0 | 1 | 1 | 1 | 0 | 0 | 1 | 0 | 1 | 1 | 2 |" in report
    assert "`shared`" not in report, "a private module's items are the root's"
    assert "(+" not in report


def test_the_table_with_a_base_shows_the_change():
    base = Counter({("(root)", "enums"): 1, ("(root)", "variants"): 3, ("gone", "functions"): 1})
    report = script.table("c", script.count(DOC), base, "abc")
    assert "| variants | 3 | 2 | -1 |" in report
    assert "| structs | 0 | 2 | +2 |" in report
    assert "| enums | 1 | 1 | 0 |" in report
    assert "`gone`" in report
    assert "2 (-1)" in report


def test_product_features_drop_test_only_and_exclusive_features():
    package = {
        "name": "aster_forge_x",
        "features": {
            "default": ["rustls-aws-lc-rs", "store"],
            "store": [],
            "rustls-aws-lc-rs": [],
            "native-tls": [],
            "test-support": [],
            "test-support-notification": [],
            "database-container-tests": ["test-support"],
            "store-tests": [],
            "helpers": ["test-support"],
        },
        "metadata": {"aster-forge": {"exclusive-features": [["rustls-aws-lc-rs", "native-tls"]]}},
    }
    assert script.product_features(package) == ["default", "rustls-aws-lc-rs", "store"]


def test_another_rustdoc_format_is_refused():
    with pytest.raises(script.FormatMismatch, match=script.NIGHTLY):
        script.count({**DOC, "format_version": script.FORMAT_VERSION + 1})


def test_an_invalid_base_leaves_no_temporary_directory(tmp_path, monkeypatch):
    monkeypatch.setattr(script.tempfile, "tempdir", str(tmp_path))
    with pytest.raises(subprocess.CalledProcessError), script.worktree("no-such-revision"):
        pass
    assert list(tmp_path.iterdir()) == []
