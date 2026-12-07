import importlib.util
from pathlib import Path

HERE = Path(__file__).resolve().parent

spec = importlib.util.spec_from_file_location("check_db_tls_selection", HERE / "check-db-tls-selection.py")
guard = importlib.util.module_from_spec(spec)
spec.loader.exec_module(guard)


def dep(name, kind=None, features=(), default=False, rename=None):
    return {
        "name": name,
        "kind": kind,
        "features": list(features),
        "uses_default_features": default,
        "rename": rename,
    }


def pkg(name, features=None, deps=(), layer="L1"):
    """A cargo-metadata package; `deps` holds dep() entries or (name, kind, features, default)."""
    return {
        "name": name,
        "features": features or {},
        "dependencies": [entry if isinstance(entry, dict) else dep(*entry) for entry in deps],
        "metadata": {"aster-forge": {"layer": layer}},
    }


def errors(*packages, exceptions=None):
    return guard.tls_errors(list(packages), {} if exceptions is None else exceptions)


class TestDbTlsSelection:
    def assert_one_error(self, found, *fragments):
        assert len(found) == 1, found
        for fragment in fragments:
            assert fragment in found[0]

    def test_runtime_neutral_derive_feature_passes(self):
        assert (
            errors(
                pkg(
                    "files",
                    {"sea-orm": ["dep:sea-orm"]},
                    [("sea-orm", None, ["macros"], False)],
                )
            )
            == []
        )

    def test_owners_may_select_the_backend(self):
        assert (
            errors(
                pkg("aster_forge_db", {"rustls-aws-lc-rs": ["sea-orm/runtime-tokio", "sqlx/tls-rustls-aws-lc-rs"]}),
                pkg(
                    "aster_forge_db_migration",
                    {"native-tls": ["aster_forge_db/native-tls", "sea-orm-migration/runtime-tokio-native-tls"]},
                    [("aster_forge_db", None, [], True)],
                ),
            )
            == []
        )

    def test_a_feature_enabling_a_driver_runtime_fails(self):
        for value in [
            "sea-orm/runtime-tokio-rustls",
            "sea-orm?/runtime-tokio-native-tls",
            "sqlx/tls-rustls",
            "sqlx/tls-rustls-aws-lc-rs",
            "sea-orm/runtime-tokio",
            "sea-orm-migration/runtime-tokio-rustls",
        ]:
            self.assert_one_error(
                errors(pkg("files", {"sea-orm": ["dep:sea-orm", value]})),
                "files",
                f"`{value}`",
            )

    def test_a_feature_selecting_the_db_backend_fails(self):
        for value in [
            "aster_forge_db/rustls-aws-lc-rs",
            "aster_forge_db/native-tls",
            "aster_forge_db?/native-tls",
            "aster_forge_db_migration/rustls-aws-lc-rs",
        ]:
            self.assert_one_error(errors(pkg("domain", {"store": [value]})), "domain", f"`{value}`")

    def test_owners_may_select_the_database_backends(self):
        assert (
            errors(
                pkg(
                    "aster_forge_db",
                    {
                        "sqlite": ["sea-orm/sqlx-sqlite", "sea-orm/sqlite-use-returning-for-3_35"],
                        "postgres": ["sea-orm/sqlx-postgres", "dep:sqlx"],
                    },
                ),
                pkg(
                    "aster_forge_db_migration",
                    {"mysql": ["aster_forge_db/mysql", "sea-orm-migration/sqlx-mysql"]},
                    [dep("aster_forge_db"), dep("sea-orm-migration")],
                ),
            )
            == []
        )

    def test_an_intermediate_crate_selecting_a_database_backend_fails(self):
        for value in [
            "aster_forge_db/sqlite",
            "aster_forge_db?/postgres",
            "aster_forge_db_migration/mysql",
            "sea-orm/sqlx-sqlite",
            "sea-orm?/sqlx-all",
            "sea-orm-migration/sqlx-postgres",
            "sqlx/mysql",
            "sqlx/sqlite-unbundled",
        ]:
            self.assert_one_error(
                errors(pkg("domain", {"store": [value]})),
                "domain",
                f"`{value}`",
                "only aster_forge_db and aster_forge_db_migration select the database backends",
            )
        self.assert_one_error(
            errors(pkg("domain", deps=[("sea-orm", None, ["macros", "sqlx-postgres"], False)])),
            "dependency `sea-orm` is declared with ['sqlx-postgres']",
            "database backends",
        )
        self.assert_one_error(
            errors(pkg("domain", deps=[("aster_forge_db_migration", None, ["sqlite"], False)])),
            "dependency `aster_forge_db_migration`",
        )
        # Dev-dependencies choose backends as a product would.
        assert (
            errors(
                pkg("domain", deps=[("aster_forge_db_migration", "dev", ["test-support", "sqlite", "postgres"], False)])
            )
            == []
        )

    def test_workspace_entries_of_the_database_drivers_select_nothing(self):
        clean = {
            "sea-orm": {"version": "2", "default-features": False, "features": ["macros", "with-chrono"]},
            "sea-orm-migration": {"version": "2", "default-features": False},
            "sqlx": {"version": "0.9", "default-features": False},
            "serde": "1",
        }
        assert guard.workspace_dependency_errors(clean) == []
        for name, entry, fragment in [
            ("sea-orm", {"default-features": False, "features": ["sqlx-sqlite", "macros"]}, "['sqlx-sqlite']"),
            ("sea-orm", {"default-features": False, "features": ["runtime-tokio-rustls"]}, "['runtime-tokio-rustls']"),
            ("sea-orm-migration", {"default-features": False, "features": ["sqlx-mysql"]}, "['sqlx-mysql']"),
            ("sqlx", {"default-features": False, "features": ["postgres"]}, "['postgres']"),
            ("sea-orm", {"version": "2"}, "default features"),
            ("sqlx", "0.9", "default features"),
        ]:
            found = guard.workspace_dependency_errors({**clean, name: entry})
            self.assert_one_error(found, f"workspace dependency `{name}`", fragment)

    def test_other_features_of_the_owners_pass(self):
        assert errors(pkg("domain", {"store": ["dep:aster_forge_db", "aster_forge_db/test-support"]})) == []

    def test_smtp_tls_is_out_of_scope(self):
        assert errors(pkg("mail", {"rustls": ["lettre/tokio1-rustls-tls"]})) == []

    def test_only_aster_forge_redis_selects_the_redis_backend(self):
        assert (
            errors(
                pkg(
                    "aster_forge_redis",
                    {"rustls-aws-lc-rs": ["redis/tokio-rustls-comp"], "native-tls": ["redis/tokio-native-tls-comp"]},
                    [("redis", None, ["tokio-comp"], False)],
                )
            )
            == []
        )
        for value in [
            "redis/tokio-rustls-comp",
            "redis?/tokio-native-tls-comp",
            "redis/tls-rustls",
            "aster_forge_redis/native-tls",
            "aster_forge_redis/rustls-aws-lc-rs",
        ]:
            self.assert_one_error(
                errors(pkg("cache", {"redis": ["dep:redis", value]})),
                "cache",
                f"`{value}`",
                "only aster_forge_redis selects the Redis TLS backend",
            )
        # Redis features that select no TLS pass.
        assert errors(pkg("cache", {"redis": ["dep:redis", "redis/script", "dep:aster_forge_redis"]})) == []

    def test_redis_consumers_may_default_to_rustls_only_through_redis_rustls(self):
        allowed = {"redis-rustls": ["aster_forge_redis?/rustls-aws-lc-rs"], "default": ["redis-rustls"]}
        for consumer in ["aster_forge_cache", "aster_forge_events", "aster_forge_config"]:
            assert errors(pkg(consumer, allowed)) == []
            # Another forward, or the same one under another name, is still a selection.
            for name, value in [
                ("redis-rustls", "aster_forge_redis/rustls-aws-lc-rs"),
                ("redis-rustls", "aster_forge_redis?/native-tls"),
                ("redis-tls", "aster_forge_redis?/rustls-aws-lc-rs"),
            ]:
                self.assert_one_error(errors(pkg(consumer, {name: [value]})), consumer, f"`{value}`", "Redis")
        # Only the three consumers may write it.
        self.assert_one_error(
            errors(pkg("aster_forge_metrics", {"redis-rustls": ["aster_forge_redis?/rustls-aws-lc-rs"]})),
            "aster_forge_metrics",
            "`aster_forge_redis?/rustls-aws-lc-rs`",
        )

    def test_depending_on_a_redis_consumer_with_its_defaults_selects_rustls(self):
        for consumer in ["aster_forge_cache", "aster_forge_events", "aster_forge_config"]:
            self.assert_one_error(
                errors(pkg("aster_forge_middleware", deps=[(consumer, None, [], True)])),
                f"dependency `{consumer}` uses its default features",
                "Redis",
                "redis-rustls",
            )
            self.assert_one_error(
                errors(pkg("aster_forge_middleware", deps=[(consumer, None, ["redis-rustls"], False)])),
                f"dependency `{consumer}` is declared with ['redis-rustls']",
            )
            self.assert_one_error(
                errors(
                    pkg(
                        "aster_forge_middleware",
                        {"cache": [f"{consumer}?/redis-rustls"]},
                        [(consumer, None, [], False)],
                    )
                ),
                f"`{consumer}?/redis-rustls`",
            )
        # The consumers among themselves too: config on events with defaults would choose for a
        # product that turned config's defaults off.
        self.assert_one_error(
            errors(pkg("aster_forge_config", deps=[("aster_forge_events", None, ["redis"], True)])),
            "aster_forge_config: dependency `aster_forge_events` uses its default features",
        )
        # Without defaults and with other features, they select nothing; a dev-dependency is exempt.
        assert (
            errors(
                pkg(
                    "aster_forge_metrics",
                    deps=[
                        ("aster_forge_cache", None, ["redis"], False),
                        ("aster_forge_config", "dev", ["redis-pubsub"], True),
                    ],
                )
            )
            == []
        )

    def test_aster_forge_redis_with_default_features_selects_a_backend(self):
        self.assert_one_error(
            errors(pkg("events", deps=[("aster_forge_redis", None, [], True)])),
            "dependency `aster_forge_redis` uses its default features",
        )
        self.assert_one_error(
            errors(pkg("events", deps=[("redis", None, ["tokio-comp", "tokio-native-tls-comp"], False)])),
            "dependency `redis`",
            "Redis",
        )

    def test_an_owner_may_select_only_its_own_family(self):
        self.assert_one_error(
            errors(pkg("aster_forge_db", {"redis": ["redis/tokio-rustls-comp"]})),
            "aster_forge_db",
            "Redis",
        )
        self.assert_one_error(
            errors(pkg("aster_forge_redis", {"db": ["sea-orm/runtime-tokio-rustls"]})),
            "aster_forge_redis",
            "database",
        )

    def test_a_dependency_declared_with_a_tls_feature_fails(self):
        self.assert_one_error(
            errors(pkg("domain", deps=[("sea-orm", None, ["runtime-tokio-rustls"], False)])),
            "dependency `sea-orm`",
        )
        self.assert_one_error(
            errors(pkg("domain", deps=[("aster_forge_db", "build", ["native-tls"], False)])),
            "dependency `aster_forge_db`",
        )

    def test_default_features_of_the_owners_fail(self):
        self.assert_one_error(
            errors(pkg("domain", deps=[("aster_forge_db", None, [], True)])),
            "default features",
        )
        # Default features of other crates are not the database choice.
        assert errors(pkg("domain", deps=[("serde", None, [], True)])) == []

    def test_intermediate_crates_never_choose_the_http_backend(self):
        # RFC 0003: a backend feature, a forward of one, or http's default (rustls-aws-lc-rs).
        self.assert_one_error(
            errors(pkg("metrics", deps=[("aster_forge_http", None, ["blocking", "rustls-aws-lc-rs"], False)])),
            "HTTP TLS",
        )
        self.assert_one_error(
            errors(pkg("auth", {"tls": ["aster_forge_http?/native-tls"]}, [dep("aster_forge_http")])),
            "`aster_forge_http?/native-tls`",
        )
        self.assert_one_error(
            errors(pkg("metrics", deps=[("aster_forge_http", None, ["blocking"], True)])),
            "default features",
        )
        self.assert_one_error(
            errors(pkg("metrics", {"tls": ["reqwest/rustls"]}, [dep("reqwest")])),
            "`reqwest/rustls`",
        )
        # Without defaults and backend features, an intermediate crate passes.
        assert errors(pkg("metrics", deps=[("aster_forge_http", None, ["blocking", "json"], False)])) == []

    def test_only_driver_crates_select_the_rustls_provider(self):
        assert (
            errors(
                pkg(
                    "aster_forge_http",
                    {"rustls-aws-lc-rs": ["reqwest/rustls", "aster_forge_tls/aws-lc-rs"]},
                    [dep("aster_forge_tls"), dep("reqwest")],
                ),
                pkg("aster_forge_tls", {"aws-lc-rs": ["dep:rustls", "rustls/aws_lc_rs"]}, [dep("rustls")], layer="L0"),
            )
            == []
        )
        self.assert_one_error(
            errors(pkg("cache", {"fast": ["aster_forge_tls/aws-lc-rs"]}, [dep("aster_forge_tls")])),
            "rustls provider",
        )
        self.assert_one_error(
            errors(pkg("cache", deps=[("rustls", None, ["std", "ring"], False)])),
            "rustls provider",
        )
        # aster_forge_tls has no default provider: depending on it with defaults chooses nothing.
        assert errors(pkg("cache", deps=[("aster_forge_tls", None, [], True)])) == []

    def test_driver_libraries_with_their_defaults_select(self):
        # reqwest's default is default-tls, rustls's default is aws-lc-rs.
        self.assert_one_error(errors(pkg("cache", deps=[("reqwest", None, [], True)])), "HTTP TLS")
        self.assert_one_error(errors(pkg("cache", deps=[("rustls", None, [], True)])), "rustls provider")
        self.assert_one_error(errors(pkg("cache", {"net": ["reqwest/default"]}, [dep("reqwest")])), "`reqwest/default`")
        self.assert_one_error(errors(pkg("cache", {"net": ["rustls?/default"]}, [dep("rustls")])), "`rustls?/default`")
        # Without defaults they choose nothing.
        assert errors(pkg("cache", deps=[("reqwest", None, ["json"], False)])) == []

    def test_dev_dependencies_and_test_support_are_exempt(self):
        assert (
            errors(
                pkg("domain", deps=[("aster_forge_db", "dev", ["rustls-aws-lc-rs"], True)]),
                pkg("aster_forge_test", {"postgres": ["sea-orm/runtime-tokio-rustls"]}, layer="test"),
            )
            == []
        )

    def test_the_owners_default_feature_counts_as_a_backend_choice(self):
        self.assert_one_error(
            errors(pkg("domain", deps=[("aster_forge_db", None, ["default"], False)])),
            "dependency `aster_forge_db`",
        )
        self.assert_one_error(
            errors(pkg("domain", {"store": ["aster_forge_db?/default"]}, [dep("aster_forge_db")])),
            "`aster_forge_db?/default`",
        )

    def test_renamed_dependencies_resolve_to_their_package(self):
        renamed = [dep("sea-orm", features=["macros"], rename="orm")]
        self.assert_one_error(
            errors(pkg("files", {"db": ["orm/runtime-tokio-rustls"]}, renamed)),
            "`orm/runtime-tokio-rustls`",
        )
        assert errors(pkg("files", {"db": ["orm?/macros"]}, renamed)) == []

    def test_forwards_to_dev_only_dependencies_are_exempt(self):
        dev_only = [dep("sea-orm", kind="dev")]
        assert errors(pkg("files", {"test-db": ["sea-orm/runtime-tokio-rustls"]}, dev_only)) == []
        # A normal binding next to the dev one still counts.
        both = [dep("sea-orm", kind="dev"), dep("sea-orm")]
        self.assert_one_error(
            errors(pkg("files", {"test-db": ["sea-orm/runtime-tokio-rustls"]}, both)),
            "`sea-orm/runtime-tokio-rustls`",
        )

    def test_exceptions_excuse_a_listed_crate_and_go_stale(self):
        offender = pkg("audit", {"db-writer": ["aster_forge_db/rustls-aws-lc-rs"]})
        assert errors(offender, exceptions={("audit", "database"): "moves"}) == []
        self.assert_one_error(errors(pkg("audit"), exceptions={("audit", "database"): "moves"}), "no longer needed")

    def test_an_exception_excuses_only_its_family(self):
        both = pkg("config", {"sea-orm": ["sea-orm/runtime-tokio-rustls"], "redis": ["redis/tokio-native-tls-comp"]})
        self.assert_one_error(
            errors(both, exceptions={("config", "database"): "moves"}),
            "`redis/tokio-native-tls-comp`",
            "Redis",
        )


class TestFixme:
    def test_a_fixme_continues_over_its_comment_lines(self):
        source = (
            "fn a() {}\n"
            "/// FIXME(TLS): we bypass x because y;\n"
            "/// remove when upstream ships z (#1).\n"
            '#[cfg(feature = "x")]\n'
            "fn b() {}\n"
        )
        found = guard.fixmes_in("lib.rs", source)
        assert [(f.line, f.text) for f in found] == [
            (2, "FIXME(TLS): we bypass x because y; remove when upstream ships z (#1)."),
        ]
        found = guard.fixmes_in("Cargo.toml", "# FIXME(TLS): a manifest workaround;\n# remove when w (#2)\nx = 1\n")
        assert found[0].text == "FIXME(TLS): a manifest workaround; remove when w (#2)"
        assert guard.fixme_errors(found) == []

    def test_a_fixme_without_remove_when_fails(self):
        found = guard.fixmes_in("Cargo.toml", "# FIXME(TLS): bypass x\n# because y\nname = 1\n")
        assert found[0].text == "FIXME(TLS): bypass x because y"
        (error,) = guard.fixme_errors(found)
        assert "Cargo.toml:1" in error
        assert 'without a "remove when" clause' in error

    def test_the_next_fixme_ends_the_previous_one(self):
        found = guard.fixmes_in("a.rs", "// FIXME(TLS): first\n// FIXME(TLS): second; remove when x (#3)\n")
        assert [f.text for f in found] == ["FIXME(TLS): first", "FIXME(TLS): second; remove when x (#3)"]
        assert len(guard.fixme_errors(found)) == 1

    def test_a_block_comment_fixme_continues_to_its_end(self):
        source = (
            "/* FIXME(TLS): workaround;\n"
            " * remove when upstream fixes this (#166)\n"
            " */\n"
            "fn a() {}\n"
            "/* FIXME(TLS): one line; remove when x (#1) */ fn b() {}\n"
        )
        found = guard.fixmes_in("lib.rs", source)
        assert [f.text for f in found] == [
            "FIXME(TLS): workaround; remove when upstream fixes this (#166)",
            "FIXME(TLS): one line; remove when x (#1)",
        ]
        assert guard.fixme_errors(found) == []

    def test_only_comments_count(self):
        source = (
            'const NOTE: &str = "FIXME(TLS): not a comment";\n'
            "let x = 1; // FIXME(TLS): trailing; remove when y (#4)\n"
            "// continues the trailing comment\n"
            "\n"
            "// a later comment does not continue it\n"
        )
        found = guard.fixmes_in("lib.rs", source)
        assert [(f.line, f.text) for f in found] == [
            (2, "FIXME(TLS): trailing; remove when y (#4) continues the trailing comment"),
        ]
        found = guard.fixmes_in(
            "Cargo.toml", 'note = "FIXME(TLS): a string"\nx = 1 # FIXME(TLS): z; remove when w (#5)\n'
        )
        assert [(f.line, f.text) for f in found] == [(2, "FIXME(TLS): z; remove when w (#5)")]

    def test_a_code_line_ends_a_line_comment_fixme(self):
        source = "// FIXME(TLS): a; remove when b (#6)\nfn f() {} // not a continuation\n"
        assert [f.text for f in guard.fixmes_in("lib.rs", source)] == ["FIXME(TLS): a; remove when b (#6)"]
