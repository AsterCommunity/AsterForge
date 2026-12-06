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

    def test_type_identifier_fields_pass_only_on_their_type(self):
        source = """
            #[derive(Debug, thiserror::Error)]
            pub enum {name} {
                #[error("redis {found} is too old, policy {policy}")]
                RedisVersionUnsupported { found: String, policy: String },
            }
        """
        self.assertEqual(summary(source.replace("{name}", "GcraStartupError")), [])
        self.assertEqual(
            summary(source.replace("{name}", "OtherStartupError")),
            [("R3", "OtherStartupError::RedisVersionUnsupported")],
        )
        self.assertEqual(
            summary(
                """
                #[derive(Debug, thiserror::Error)]
                pub enum ForgeMigrationsAssemblyError {
                    #[error("entry {entry} of {domain}: {reason}")]
                    InvalidEntryName { domain: ReverseDns, entry: String, reason: String },
                }
                """
            ),
            [("R3", "ForgeMigrationsAssemblyError::InvalidEntryName")],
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


class R4ReviewRegressionTests(unittest.TestCase):
    def test_a_container_with_a_callback_still_holds_a_driver_error(self):
        found = summary(
            """
            #[derive(Debug)]
            struct State { result: Result<fn(), sqlx::Error> }
            #[derive(Debug)]
            struct Hooks {
                on_error: Option<Box<dyn Fn(&sqlx::Error) -> bool + Send>>,
                compute: &'static dyn Fn() -> Result<(), sqlx::Error>,
            }
            """
        )
        self.assertEqual(found, [("R4", "State")])

    def test_imports_inside_test_code_do_not_rebind_production_names(self):
        source = """
            use {first};
            #[derive(Debug)]
            struct State {{ error: Error }}
            #[cfg(test)]
            mod tests {{
                use {second};
            }}
        """
        self.assertEqual(summary(source.format(first="std::io::Error", second="sqlx::Error")), [])
        self.assertEqual(
            summary(source.format(first="sqlx::Error", second="std::io::Error")), [("R4", "State")]
        )


class R4OperatorDetailTests(unittest.TestCase):
    def test_a_read_outside_the_startup_paths_fails_and_names_the_function(self):
        found = findings(
            """
            impl Handler {
                fn respond(&self, error: &ForgeMigrationsError) -> String {
                    format!("{}", error.operator_detail())
                }
            }
            fn log_it(error: &ConfigCoreError) {
                eprintln!("{}", error
                    . operator_detail ());
            }
            """
        )
        self.assertEqual([(f.rule, f.item, f.line) for f in found], [("R4", "Handler::respond", 4), ("R4", "log_it", 9)])
        self.assertIn("operator_detail", found[0].detail)

    def test_accessors_definitions_paths_test_code_and_startup_files_pass(self):
        source = """
            impl AppError {
                pub fn operator_detail(&self) -> String {
                    match self { Self::Config(error) => error.operator_detail().to_string(), _ => String::new() }
                }
            }
            impl ForgeMigrationsError {
                pub fn operator_detail(&self) -> OperatorDetail<'_> {
                    crate::operator_detail::operator_detail(self)
                }
            }
            // error.operator_detail() in a comment, and in a string:
            const DOC: &str = "error.operator_detail()";
            #[cfg(test)]
            mod tests {
                fn detail(error: &ForgeMigrationsError) -> String { error.operator_detail().to_string() }
            }
        """
        self.assertEqual(findings(source), [])
        startup = "fn run() { eprintln!(\"{}\", error.operator_detail()); }\n"
        for path in sorted(guard.OPERATOR_DETAIL_CALLERS):
            with self.subTest(path=path):
                self.assertEqual(findings(startup, path), [])
        self.assertEqual(summary(startup, "templates/aster-service-actix/src/api/mod.rs"), [("R4", "run")])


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
        "crates/a/Cargo.toml": '[package]\nname = "a"\n[package.metadata.aster-forge]\nlayer = "L0"\n',
        "crates/a/src/lib.rs": """
            mod store;
            #[cfg(test)]
            mod helpers;
            fn f() { tracing::warn!(error = %error); }
        """,
        "crates/a/src/store.rs": "fn g() { tracing::warn!(error = %error); }\n",
        "crates/a/src/helpers.rs": "fn h() { tracing::warn!(error = %error); }\n",
        "crates/a/src/helpers/nested.rs": "fn i() { tracing::warn!(error = %error); }\n",
        "crates/t/Cargo.toml": '[package]\nname = "t"\n[package.metadata.aster-forge]\nlayer = "test"\n',
        "crates/t/src/lib.rs": "fn j() { tracing::warn!(error = %error); }\n",
        "templates/s/src/api.rs": """
            fn k() { eprintln!("{}", error.operator_detail()); }
            #[derive(Debug, thiserror::Error)]
            pub enum AppError { #[error("{0}")] Database(String) }
        """,
        "templates/s/src/runtime/entrypoint.rs": "fn l() { tracing::warn!(error = %error); }\n",
        "templates/s/tests/startup.rs": "fn m() { eprintln!(\"{}\", error.operator_detail()); }\n",
        "templates/s/src/lib.rs": "mod api;\n#[cfg(test)]\nmod helpers;\n",
        "templates/s/src/helpers.rs": "fn n() { eprintln!(\"{}\", error.operator_detail()); }\n",
    }

    def test_scans_tracked_library_files_and_skips_test_modules_and_test_crates(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            git_repository(root, self.FILES)
            found, scanned = guard.repository_findings(root)
        # The template is scanned for `operator_detail` reads only: its errors are the product's.
        self.assertEqual(sorted(f.key for f in found), [
            "crates/a/src/lib.rs:f:R6",
            "crates/a/src/store.rs:g:R6",
            "templates/s/src/api.rs:k:R4",
        ])
        # A test-only module the template declares is skipped like a crate's.
        self.assertEqual(scanned, 5)

    def test_test_only_modules_inside_inline_modules_resolve_under_their_parents(self):
        files = {
            "crates/a/Cargo.toml": self.FILES["crates/a/Cargo.toml"],
            "crates/a/src/lib.rs": """
                mod helpers;
                mod production {
                    #[cfg(test)]
                    mod helpers;
                }
            """,
            "crates/a/src/helpers.rs": "fn shipped() { tracing::warn!(error = %error); }\n",
            "crates/a/src/production/helpers.rs": "fn test_only() { tracing::warn!(error = %error); }\n",
        }
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            git_repository(root, files)
            found, scanned = guard.repository_findings(root)
        self.assertEqual([f.key for f in found], ["crates/a/src/helpers.rs:shipped:R6"])
        self.assertEqual(scanned, 2)

    def test_main_reports_every_finding_with_file_line_and_rule(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            git_repository(root, self.FILES)
            stderr, stdout = io.StringIO(), io.StringIO()
            with contextlib.redirect_stderr(stderr), contextlib.redirect_stdout(stdout):
                code = guard.main(["--root", str(root)])
            self.assertEqual(code, 1)
            self.assertRegex(stderr.getvalue(), r"crates/a/src/lib\.rs:5: R6 f: `%error`.*AGENTS\.md")
            self.assertRegex(stderr.getvalue(), r"crates/a/src/store\.rs:1: R6 g")
            self.assertRegex(stderr.getvalue(), r"templates/s/src/api\.rs:2: R4 k: `\.operator_detail\(\)`")
            self.assertIn("3 error-type convention problem(s)", stderr.getvalue())

            clean = {
                name: text
                for name, text in self.FILES.items()
                if name.startswith("crates/a/") and name.endswith((".toml", "helpers.rs"))
            }
            clean["crates/a/src/lib.rs"] = "#[cfg(test)]\nmod helpers;\n"
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            git_repository(root, clean)
            stdout = io.StringIO()
            with contextlib.redirect_stderr(io.StringIO()), contextlib.redirect_stdout(stdout):
                code = guard.main(["--root", str(root)])
            self.assertEqual(code, 0)
            self.assertIn("error types: 1 files follow", stdout.getvalue())


class CheckTests(unittest.TestCase):
    def test_every_finding_is_an_error(self):
        site = guard.Finding("crates/a/src/lib.rs", 3, "R6", "f", "`%error` in a log macro")
        errors = guard.check([site._replace(line=9), site])
        self.assertEqual(len(errors), 2)
        self.assertTrue(errors[0].startswith("crates/a/src/lib.rs:3: R6 f: `%error` in a log macro; "))
        self.assertEqual(guard.check([]), [])

    def test_the_type_allowances_name_error_types(self):
        for name, fields in guard.TYPE_IDENTIFIER_FIELDS.items():
            with self.subTest(name=name):
                self.assertTrue(name.endswith(guard.ERROR_SUFFIXES))
                self.assertTrue(fields)
                self.assertFalse(fields & guard.MESSAGE_FIELDS)

    def test_every_operator_detail_caller_is_a_tracked_file(self):
        for path in guard.OPERATOR_DETAIL_CALLERS:
            with self.subTest(path=path):
                self.assertTrue((ROOT / path).is_file(), path)


class WorkspaceTests(unittest.TestCase):
    def test_real_repository_passes(self):
        found, scanned = guard.repository_findings(ROOT)
        self.assertGreater(scanned, 100)
        self.assertEqual(guard.check(found), [])


if __name__ == "__main__":
    unittest.main()
