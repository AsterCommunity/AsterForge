import contextlib
import importlib.util
import io
from pathlib import Path
import subprocess
import tempfile
import textwrap
import unittest


HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]

spec = importlib.util.spec_from_file_location("check_error_types", HERE / "check-error-types.py")
guard = importlib.util.module_from_spec(spec)
spec.loader.exec_module(guard)


def findings(source, path="crates/x/src/lib.rs"):
    return guard.file_findings(path, textwrap.dedent(source))[0]


def summary(source, path="crates/x/src/lib.rs"):
    """(rule, item) of every finding, in source order."""
    return [(f.rule, f.item) for f in findings(source, path)]


class SanitizeTests(unittest.TestCase):
    def test_blanks_comments_and_literal_contents_but_keeps_offsets_and_lines(self):
        source = 'let a = "x // y"; // %error\n/* ?err\n */ let b = \'"\'; let c = r#"%e"#;\n'
        code = guard.sanitize(source)
        self.assertEqual(len(code), len(source))
        self.assertEqual(code.count("\n"), source.count("\n"))
        for hidden in ("%error", "?err", "%e", "x // y"):
            self.assertNotIn(hidden, code)
        self.assertIn('let a = "      ";', code)
        self.assertIn("let c = r#\"  \"#;", code)

    def test_lifetimes_and_raw_identifiers_survive(self):
        code = guard.sanitize("fn f<'a>(x: &'a str, r#type: u8) -> char { 'x' }")
        self.assertIn("<'a>", code)
        self.assertIn("&'a str", code)
        self.assertIn("r#type", code)
        self.assertIn("' '", code)


class R2Tests(unittest.TestCase):
    def test_interpolated_tuple_source_fails(self):
        self.assertEqual(
            summary(
                """
                #[derive(Debug, thiserror::Error)]
                pub enum CacheError {
                    #[error("redis failed: {0}")]
                    Redis(#[from] RedisClientError),
                }
                """
            ),
            [("R2", "CacheError::Redis")],
        )

    def test_named_source_with_format_spec_and_implicit_source_fail(self):
        found = summary(
            """
            #[derive(Debug, thiserror::Error)]
            pub enum SyncError {
                #[error("sync failed: {source:?}")]
                Explicit { #[source] source: std::io::Error },
                #[error("{} failed: {source}", path.display())]
                Implicit { path: PathBuf, source: std::io::Error },
            }
            """
        )
        self.assertEqual(found, [("R2", "SyncError::Explicit"), ("R2", "SyncError::Implicit")])

    def test_extra_arguments_naming_the_source_fail(self):
        found = summary(
            """
            #[derive(Debug, thiserror::Error)]
            pub enum OpenError {
                #[error("open failed: {}", .0)]
                Dotted(#[source] std::io::Error),
                #[error("open failed: {cause}", cause = .inner)]
                Named { #[from] inner: std::io::Error },
                #[error("open failed: {}", inner)]
                Bare { #[source] inner: std::io::Error },
            }
            """
        )
        self.assertEqual(
            found, [("R2", "OpenError::Dotted"), ("R2", "OpenError::Named"), ("R2", "OpenError::Bare")]
        )

    def test_struct_error_interpolating_its_source_fails(self):
        self.assertEqual(
            summary(
                """
                #[derive(Debug, thiserror::Error)]
                #[error("read failed: {source}")]
                pub struct ReadError { source: std::io::Error }
                """
            ),
            [("R2", "ReadError")],
        )

    def test_fixed_text_transparent_escaped_braces_and_derived_values_pass(self):
        self.assertEqual(
            summary(
                """
                #[derive(Debug, thiserror::Error)]
                pub enum GoodError {
                    #[error("the redis client failed")]
                    Redis(#[from] RedisClientError),
                    #[error(transparent)]
                    Pass(#[from] std::io::Error),
                    #[error("literal {{0}} braces")]
                    Braces(#[source] std::io::Error),
                    #[error("{table} failed: {}", .source.kind())]
                    Kind { table: &'static str, #[source] source: std::io::Error },
                    #[error(r"raw {0} text")]
                    Raw(u32),
                }
                """
            ),
            [],
        )


class R3Tests(unittest.TestCase):
    def test_message_strings_in_public_error_types_fail(self):
        found = summary(
            """
            #[derive(Debug, thiserror::Error)]
            pub enum ConfigError {
                #[error("invalid value: {0}")]
                InvalidValue(String),
                #[error("store failed")]
                Store { message: String },
                #[error("bad value {value}")]
                Value { value: Option<String> },
                #[error("detail")]
                Detail { reason: Box<str> },
            }
            """
        )
        self.assertEqual(
            found,
            [
                ("R3", "ConfigError::InvalidValue"),
                ("R3", "ConfigError::Store"),
                ("R3", "ConfigError::Value"),
                ("R3", "ConfigError::Detail"),
            ],
        )

    def test_kind_message_struct_fails_on_the_type(self):
        self.assertEqual(
            summary(
                """
                #[derive(Debug, thiserror::Error)]
                #[error("csrf {kind:?}: {message}")]
                pub struct CsrfError { kind: CsrfErrorKind, message: String }
                """
            ),
            [("R3", "CsrfError")],
        )

    def test_hand_written_display_assumes_an_unnamed_string_is_printed(self):
        self.assertEqual(
            summary(
                """
                #[derive(Debug)]
                pub enum XmlError { InvalidXml(String), Io(std::io::Error) }
                """
            ),
            [("R3", "XmlError::InvalidXml")],
        )

    def test_identifiers_static_text_and_private_types_pass(self):
        self.assertEqual(
            summary(
                """
                #[derive(Debug, thiserror::Error)]
                pub enum StoreError {
                    #[error("unknown key {key} in {table}")]
                    Unknown { key: String, table: String },
                    #[error("carried, not printed")]
                    Carried(String),
                    #[error("invalid {field}: {problem}")]
                    Invalid { field: &'static str, problem: FieldProblem },
                }
                #[derive(Debug, thiserror::Error)]
                pub(crate) enum InternalError {
                    #[error("{0}")]
                    Text(String),
                }
                #[derive(Debug)]
                pub struct Report { message: String }
                """
            ),
            [],
        )


class R4Tests(unittest.TestCase):
    def test_raw_driver_errors_fail_through_paths_aliases_modules_and_globs(self):
        found = findings(
            """
            use sea_orm::{DbErr, EntityTrait};
            use lettre::transport::smtp::Error as SmtpError;
            use lettre::transport::smtp;
            use redis::*;

            #[derive(Debug)]
            pub enum MigrationError { History(#[source] DbErr), Full(sea_orm::DbErr) }
            #[derive(Debug)]
            struct Delivery { error: SmtpError, other: smtp::Error, redis: RedisError }
            """
        )
        self.assertEqual(
            [(f.rule, f.item) for f in found],
            [("R4", "MigrationError")] * 2 + [("R4", "Delivery")] * 3,
        )

    def test_secret_fields_fail_and_look_alikes_pass(self):
        found = summary(
            """
            #[derive(Debug, Clone)]
            pub struct MailRuntimeSettings {
                pub smtp_password: String,
                pub client_secret: Option<String>,
                pub api_key: Vec<u8>,
                pub access_token: String,
                pub password_hash: String,
                pub token: String,
                pub token_url: Option<String>,
                pub secret: SecretString,
                pub host: String,
            }
            """
        )
        self.assertEqual(found, [("R4", "MailRuntimeSettings")] * 4)

    def test_hand_written_debug_callbacks_and_unimported_names_pass(self):
        self.assertEqual(
            summary(
                """
                pub struct Settings { password: String, error: sea_orm::DbErr }
                impl fmt::Debug for Settings { fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { Ok(()) } }
                #[derive(Debug)]
                struct Derived { compute: fn(&QueryResult) -> Result<Vec<u8>, sea_orm::DbErr> }
                #[derive(Debug)]
                struct Local { error: DbErr }
                """
            ),
            [],
        )


class R6Tests(unittest.TestCase):
    def test_display_logging_fails_and_names_the_enclosing_function(self):
        found = findings(
            """
            impl<T: Clone> Worker<T> where T: Send {
                async fn run(&self) {
                    if let Err(error) = step().await {
                        tracing::warn!(error = %error, "step failed");
                    }
                    match other() {
                        Err(err) => warn!(?err, "other failed"),
                        Err(e) => tracing::event!(Level::ERROR, error = e.to_string(), "x"),
                    }
                }
            }
            fn free(x: [u8; 4]) {
                log::error!("failed: {}", 1, error = %error);
            }
            """
        )
        self.assertEqual(
            [(f.rule, f.item, f.line) for f in found],
            [("R6", "Worker::run", 5), ("R6", "Worker::run", 8), ("R6", "Worker::run", 9), ("R6", "free", 14)],
        )

    def test_error_objects_fields_strings_comments_and_non_log_code_pass(self):
        self.assertEqual(
            summary(
                """
                fn f() {
                    tracing::warn!(error = &error as &dyn std::error::Error, "failed");
                    tracing::warn!(kind = %error.kind(), "failed: %error");
                    // tracing::warn!(error = %error);
                    let text = error.to_string();
                    let ratio = total % e;
                }
                """
            ),
            [],
        )

    def test_trait_impls_name_the_implementing_type(self):
        found = findings(
            """
            mod inner {
                impl<'a> crate::Sink for &'a Writer {
                    fn flush(&self) { tracing::warn!(%error); }
                }
            }
            """
        )
        self.assertEqual([f.item for f in found], ["inner::Writer::flush"])


class R7Tests(unittest.TestCase):
    def test_non_exhaustive_error_enums_fail(self):
        found = summary(
            """
            #[derive(Debug, thiserror::Error)]
            #[non_exhaustive]
            pub enum StoreError { #[error("a")] A }
            #[non_exhaustive]
            #[derive(Debug)]
            pub enum FieldProblem { Empty }
            #[non_exhaustive]
            pub enum Phase { Start }
            #[non_exhaustive]
            pub struct LimitError { pub max: u32 }
            """
        )
        self.assertEqual(found, [("R7", "StoreError"), ("R7", "FieldProblem")])


class TestCodeTests(unittest.TestCase):
    VIOLATION = """
        #[derive(Debug)]
        pub struct Settings { password: String }
        fn f() { tracing::warn!(error = %error); }
    """

    def test_test_items_and_test_only_cfgs_are_skipped(self):
        self.assertEqual(
            summary(
                """
                #[cfg(test)]
                mod tests {
                    #[derive(Debug)]
                    pub struct Settings { password: String }
                    fn f() { tracing::warn!(error = %error); }
                }
                #[test]
                fn case() { tracing::warn!(error = %error); }
                #[tokio::test(flavor = "multi_thread")]
                async fn async_case() { tracing::warn!(error = %error); }
                #[cfg(all(test, feature = "x"))]
                fn helper() { tracing::warn!(error = %error); }
                """
            ),
            [],
        )

    def test_cfg_that_holds_outside_tests_is_scanned(self):
        found = summary(
            """
            #[cfg(any(test, feature = "test-support"))]
            fn helper() { tracing::warn!(error = %error); }
            """
        )
        self.assertEqual(found, [("R6", "helper")])

    def test_test_paths_and_test_files_are_skipped(self):
        for path in (
            "crates/x/src/tests.rs",
            "crates/x/src/store/tests.rs",
            "crates/x/src/lock_tests.rs",
            "crates/x/src/test_support.rs",
            "crates/x/src/test_support/mod.rs",
            "crates/x/tests/sqlite.rs",
            "crates/x/benches/parse.rs",
            "crates/x/examples/demo.rs",
            "crates/x/fuzz/fuzz_targets/parse.rs",
        ):
            with self.subTest(path=path):
                self.assertEqual(findings(self.VIOLATION, path), [])
        self.assertEqual(findings("#![cfg(test)]\n" + self.VIOLATION), [])
        self.assertEqual(len(findings(self.VIOLATION)), 2)


def git_repository(root, files):
    for name, text in files.items():
        (root / name).parent.mkdir(parents=True, exist_ok=True)
        (root / name).write_text(textwrap.dedent(text))
    subprocess.run(["git", "init", "-q"], cwd=root, check=True)
    subprocess.run(["git", "add", "."], cwd=root, check=True)


class RepositoryTests(unittest.TestCase):
    FILES = {
        "Cargo.toml": '[workspace]\nmembers = ["crates/a", "crates/t"]\nexclude = ["tools/release"]\n',
        "crates/a/Cargo.toml": '[package]\nname = "a"\nversion = "0.1.0"\nedition = "2024"\n'
        '[package.metadata.aster-forge]\nlayer = "L0"\n',
        "crates/a/src/lib.rs": """
            mod store;
            #[cfg(test)]
            mod helpers;
            fn f() { tracing::warn!(error = %error); }
        """,
        "crates/a/src/store.rs": "fn g() { tracing::warn!(error = %error); }\n",
        "crates/a/src/helpers.rs": "fn h() { tracing::warn!(error = %error); }\n",
        "crates/a/src/helpers/nested.rs": "fn i() { tracing::warn!(error = %error); }\n",
        "crates/t/Cargo.toml": '[package]\nname = "t"\nversion = "0.1.0"\nedition = "2024"\n'
        '[package.metadata.aster-forge]\nlayer = "test"\n',
        "crates/t/src/lib.rs": "fn j() { tracing::warn!(error = %error); }\n",
    }

    def test_scans_tracked_library_files_and_skips_test_modules_and_test_crates(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            git_repository(root, self.FILES)
            found, scanned = guard.repository_findings(root)
        self.assertEqual(sorted(f.key for f in found), [
            "crates/a/src/lib.rs:f:R6",
            "crates/a/src/store.rs:g:R6",
        ])
        self.assertEqual(scanned, 2)

    def test_main_reports_file_line_and_rule_and_counts_exceptions(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            git_repository(root, self.FILES)
            saved = guard.EXCEPTIONS
            try:
                guard.EXCEPTIONS = {"crates/a/src/store.rs:g:R6": 1}
                stderr, stdout = io.StringIO(), io.StringIO()
                with contextlib.redirect_stderr(stderr), contextlib.redirect_stdout(stdout):
                    code = guard.main(["--root", str(root)])
                self.assertEqual(code, 1)
                self.assertRegex(stderr.getvalue(), r"crates/a/src/lib\.rs:5: R6 f: `%error`.*AGENTS\.md")
                self.assertNotIn("store.rs", stderr.getvalue())

                guard.EXCEPTIONS = {"crates/a/src/store.rs:g:R6": 1, "crates/a/src/lib.rs:f:R6": 1}
                with contextlib.redirect_stderr(io.StringIO()), contextlib.redirect_stdout(stdout):
                    code = guard.main(["--root", str(root)])
                self.assertEqual(code, 0)
                self.assertIn("(2 TODO exceptions left: R6 2)", stdout.getvalue())
            finally:
                guard.EXCEPTIONS = saved


def package(name, *deps):
    """A cargo-metadata package entry; `deps` holds (name, kind) pairs."""
    return {
        "name": name,
        "manifest_path": f"/repo/crates/{name}/Cargo.toml",
        "dependencies": [{"name": dep, "kind": kind} for dep, kind in deps],
    }


class DependencyTests(unittest.TestCase):
    def test_normal_and_build_dependencies_on_anyhow_or_eyre_fail(self):
        found = guard.dependency_findings(
            [package("a", ("anyhow", None)), package("b", ("eyre", "build")), package("c", ("thiserror", None))],
            Path("/repo"),
        )
        self.assertEqual(
            [(f.key, f.detail) for f in found],
            [
                ("crates/a/Cargo.toml:a:anyhow", "normal dependency on anyhow"),
                ("crates/b/Cargo.toml:b:anyhow", "build dependency on eyre"),
            ],
        )

    def test_dev_dependencies_pass(self):
        found = guard.dependency_findings(
            [package("a", ("anyhow", "dev"), ("eyre", "dev"))], Path("/repo")
        )
        self.assertEqual(found, [])

    def test_members_are_checked_and_excluded_tools_are_ignored(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            files = dict(RepositoryTests.FILES)
            files["crates/a/Cargo.toml"] += '\n[dependencies]\nanyhow = "1"\n[dev-dependencies]\neyre = "0.6"\n'
            files["tools/release/Cargo.toml"] = (
                '[package]\nname = "release"\nversion = "0.1.0"\nedition = "2024"\n'
                '[workspace]\n[dependencies]\nanyhow = "1"\n'
            )
            files["tools/release/src/main.rs"] = "fn main() {}\n"
            git_repository(root, files)
            found = guard.dependency_findings(guard.workspace_packages(root), root)
        self.assertEqual([(f.key, f.line) for f in found], [("crates/a/Cargo.toml:a:anyhow", 9)])


class ExceptionTests(unittest.TestCase):
    SITE = guard.Finding("crates/a/src/lib.rs", 3, "R6", "f", "`%error` in a log macro")

    def test_new_violation_fails(self):
        errors = guard.check([self.SITE], {})
        self.assertEqual(len(errors), 1)
        self.assertIn("crates/a/src/lib.rs:3: R6 f", errors[0])

    def test_excepted_violation_passes(self):
        self.assertEqual(guard.check([self.SITE], {"crates/a/src/lib.rs:f:R6": 1}), [])

    def test_a_new_site_beyond_the_excepted_count_fails(self):
        second = self.SITE._replace(line=9)
        errors = guard.check([self.SITE, second], {"crates/a/src/lib.rs:f:R6": 1})
        self.assertEqual(len(errors), 2)
        self.assertIn("2 sites, 1 excepted", errors[1])

    def test_exceptions_only_shrink(self):
        errors = guard.check([self.SITE], {"crates/a/src/lib.rs:f:R6": 2, "crates/a/src/lib.rs:gone:R3": 1})
        self.assertEqual(len(errors), 2)
        self.assertIn("crates/a/src/lib.rs:f:R6: exception covers 2 site(s) but 1 remain; lower it to 1", errors[0])
        self.assertIn("crates/a/src/lib.rs:gone:R3: exception covers 1 site(s) but 0 remain; delete it", errors[1])

    def test_every_exception_is_a_well_formed_key_for_a_tracked_file(self):
        for key, count in guard.EXCEPTIONS.items():
            with self.subTest(key=key):
                path, item, rule = key.split(":", 2)[0], key.split(":", 1)[1].rsplit(":", 1)[0], key.rsplit(":", 1)[1]
                self.assertIn(rule, guard.RULES)
                self.assertRegex(item, r"^[A-Za-z_][\w:]*$|^-$")
                self.assertTrue((ROOT / path).is_file(), path)
                self.assertGreater(count, 0)


class WorkspaceTests(unittest.TestCase):
    def test_real_repository_passes(self):
        found, scanned = guard.repository_findings(ROOT)
        self.assertGreater(scanned, 100)
        self.assertEqual(guard.check(found, guard.EXCEPTIONS), [])


if __name__ == "__main__":
    unittest.main()
