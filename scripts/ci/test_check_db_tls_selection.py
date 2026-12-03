import importlib.util
from pathlib import Path
import unittest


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


class DbTlsSelectionTests(unittest.TestCase):
    def assert_one_error(self, found, *fragments):
        self.assertEqual(len(found), 1, found)
        for fragment in fragments:
            self.assertIn(fragment, found[0])

    def test_runtime_neutral_derive_feature_passes(self):
        self.assertEqual(
            errors(
                pkg(
                    "files",
                    {"sea-orm": ["dep:sea-orm"]},
                    [("sea-orm", None, ["macros"], False)],
                )
            ),
            [],
        )

    def test_owners_may_select_the_backend(self):
        self.assertEqual(
            errors(
                pkg("aster_forge_db", {"rustls": ["sea-orm/runtime-tokio-rustls"]}),
                pkg(
                    "aster_forge_db_migration",
                    {"native-tls": ["aster_forge_db/native-tls", "sea-orm-migration/runtime-tokio-native-tls"]},
                    [("aster_forge_db", None, [], True)],
                ),
            ),
            [],
        )

    def test_a_feature_enabling_a_driver_runtime_fails(self):
        for value in [
            "sea-orm/runtime-tokio-rustls",
            "sea-orm?/runtime-tokio-native-tls",
            "sqlx/tls-rustls",
            "sea-orm-migration/runtime-tokio-rustls",
        ]:
            self.assert_one_error(
                errors(pkg("files", {"sea-orm": ["dep:sea-orm", value]})),
                "files",
                f"`{value}`",
            )

    def test_a_feature_selecting_the_db_backend_fails(self):
        for value in ["aster_forge_db/rustls", "aster_forge_db?/native-tls", "aster_forge_db_migration/rustls"]:
            self.assert_one_error(errors(pkg("domain", {"store": [value]})), "domain", f"`{value}`")

    def test_other_features_of_the_owners_pass(self):
        self.assertEqual(errors(pkg("domain", {"store": ["dep:aster_forge_db", "aster_forge_db/system-config"]})), [])

    def test_smtp_tls_is_out_of_scope(self):
        self.assertEqual(errors(pkg("mail", {"rustls": ["lettre/tokio1-rustls-tls"]})), [])

    def test_only_aster_forge_redis_selects_the_redis_backend(self):
        self.assertEqual(
            errors(
                pkg(
                    "aster_forge_redis",
                    {"rustls": ["redis/tokio-rustls-comp"], "native-tls": ["redis/tokio-native-tls-comp"]},
                    [("redis", None, ["tokio-comp"], False)],
                )
            ),
            [],
        )
        for value in ["redis/tokio-rustls-comp", "redis?/tokio-native-tls-comp", "redis/tls-rustls", "aster_forge_redis/native-tls"]:
            self.assert_one_error(
                errors(pkg("cache", {"redis": ["dep:redis", value]})),
                "cache",
                f"`{value}`",
                "only aster_forge_redis selects the Redis TLS backend",
            )
        # Redis features that select no TLS pass.
        self.assertEqual(errors(pkg("cache", {"redis": ["dep:redis", "redis/script", "dep:aster_forge_redis"]})), [])

    def test_aster_forge_redis_with_default_features_selects_rustls(self):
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
        self.assertEqual(errors(pkg("domain", deps=[("serde", None, [], True)])), [])

    def test_dev_dependencies_and_test_support_are_exempt(self):
        self.assertEqual(
            errors(
                pkg("domain", deps=[("aster_forge_db", "dev", ["rustls"], True)]),
                pkg("aster_forge_test", {"postgres": ["sea-orm/runtime-tokio-rustls"]}, layer="test"),
            ),
            [],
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
        self.assertEqual(errors(pkg("files", {"db": ["orm?/macros"]}, renamed)), [])

    def test_forwards_to_dev_only_dependencies_are_exempt(self):
        dev_only = [dep("sea-orm", kind="dev")]
        self.assertEqual(errors(pkg("files", {"test-db": ["sea-orm/runtime-tokio-rustls"]}, dev_only)), [])
        # A normal binding next to the dev one still counts.
        both = [dep("sea-orm", kind="dev"), dep("sea-orm")]
        self.assert_one_error(
            errors(pkg("files", {"test-db": ["sea-orm/runtime-tokio-rustls"]}, both)),
            "`sea-orm/runtime-tokio-rustls`",
        )

    def test_exceptions_excuse_a_listed_crate_and_go_stale(self):
        offender = pkg("audit", {"db-writer": ["aster_forge_db/rustls"]})
        self.assertEqual(errors(offender, exceptions={("audit", "database"): "moves"}), [])
        self.assert_one_error(errors(pkg("audit"), exceptions={("audit", "database"): "moves"}), "no longer needed")

    def test_an_exception_excuses_only_its_family(self):
        both = pkg("config", {"sea-orm": ["sea-orm/runtime-tokio-rustls"], "redis": ["redis/tokio-native-tls-comp"]})
        self.assert_one_error(
            errors(both, exceptions={("config", "database"): "moves"}),
            "`redis/tokio-native-tls-comp`",
            "Redis",
        )


if __name__ == "__main__":
    unittest.main()
