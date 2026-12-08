import importlib.util
from pathlib import Path

HERE = Path(__file__).resolve().parent

spec = importlib.util.spec_from_file_location("check_todo_markers", HERE / "check-todo-markers.py")
guard = importlib.util.module_from_spec(spec)
spec.loader.exec_module(guard)


def markers(path, source):
    return guard._markers.fixmes_in(path, source, guard.TAG)


class TestTodoMarkers:
    def test_a_complete_marker_passes_and_continues_over_its_lines(self):
        source = (
            "/// Docs.\n"
            "///\n"
            "/// TODO(1.0): keeps the old name for stored rows;\n"
            "/// remove when every product migrated (#399).\n"
            "pub fn f() {}\n"
        )
        (found,) = markers("lib.rs", source)
        assert found.line == 3
        assert found.text == "TODO(1.0): keeps the old name for stored rows; remove when every product migrated (#399)."
        assert guard.marker_errors([found]) == []

    def test_a_manifest_marker_is_read(self):
        (found,) = markers("Cargo.toml", "# TODO(1.0): a legacy test;\n# remove when x (#5)\n[[test]]\n")
        assert guard.marker_errors([found]) == []

    def test_a_marker_needs_remove_when_and_an_issue(self):
        (no_condition,) = markers("a.rs", "// TODO(1.0): keeps x (#5)\n")
        (no_issue,) = markers("b.rs", "// TODO(1.0): keeps x; remove when y\n")
        (neither,) = markers("c.rs", "// TODO(1.0): keeps x\n")
        assert 'without a "remove when" clause;' in guard.marker_errors([no_condition])[0]
        assert "without an issue reference;" in guard.marker_errors([no_issue])[0]
        assert 'without a "remove when" clause or an issue reference;' in guard.marker_errors([neither])[0]

    def test_other_tags_are_not_markers(self):
        assert markers("a.rs", "// TODO(AsterFS): something\n// FIXME(TLS): x; remove when y (#1)\n") == []

    def test_other_spellings_of_the_tag_fail(self):
        source = "// TODO(v1.0.0): a\n// TODO(1.0.0): b\n// TODO(v1): c\n// TODO(1.0): d; remove when e (#1)\n"
        errors = guard.spelling_errors("a.rs", source)
        assert [error.split(": ", 1)[0] for error in errors] == ["a.rs:1", "a.rs:2", "a.rs:3"]
        assert "`TODO(v1.0.0)` is spelled `TODO(1.0)`" in errors[0]

    def test_another_tagged_marker_ends_the_marker(self):
        # A TODO(1.0) without its own condition must not borrow the next marker's.
        source = "// TODO(1.0): retains an old field\n// FIXME(TLS): bypass; remove when upstream fixes it (#12)\n"
        (todo,) = markers("a.rs", source)
        assert todo.text == "TODO(1.0): retains an old field"
        assert 'without a "remove when" clause or an issue reference;' in guard.marker_errors([todo])[0]
        (fixme,) = guard._markers.fixmes_in("a.rs", source)
        assert guard._markers.fixme_errors([fixme]) == []
        # The same inside one block or doc comment.
        block = "/* TODO(1.0): retains an old field\n * TODO(AsterFS): remove when x (#1) */\n"
        (todo,) = markers("b.rs", block)
        assert todo.text == "TODO(1.0): retains an old field"
        # And the other way round: a FIXME(TLS) does not take a TODO's condition.
        reverse = "// FIXME(TLS): bypass\n// TODO(1.0): keeps x; remove when y (#2)\n"
        (fixme,) = guard._markers.fixmes_in("c.rs", reverse)
        assert len(guard._markers.fixme_errors([fixme])) == 1
