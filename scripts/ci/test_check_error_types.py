import importlib.util
import subprocess
import textwrap
from pathlib import Path

import pytest
from error_types import rules
from error_types.model import (
    ERROR_SUFFIXES,
    MESSAGE_FIELDS,
    OPERATOR_DETAIL_CALLERS,
    R7_NON_EXHAUSTIVE_ALLOWED,
    TYPE_IDENTIFIER_FIELDS,
    Finding,
)
from error_types.repository import check, repository_findings
from error_types.rules import file_findings
from rust_syntax import UnparsableSource

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]

spec = importlib.util.spec_from_file_location("check_error_types", HERE / "check-error-types.py")
guard = importlib.util.module_from_spec(spec)
spec.loader.exec_module(guard)


def findings(source, path="crates/x/src/lib.rs"):
    return file_findings(path, textwrap.dedent(source))[0]


@pytest.fixture(autouse=True)
def no_signed_r7_entries(monkeypatch):
    """The repository-level tests scan synthetic repositories the real signature table cannot
    match; a test that needs signed entries sets its own."""
    monkeypatch.setattr(rules, "R7_NON_EXHAUSTIVE_ALLOWED", {})


def summary(source, path="crates/x/src/lib.rs"):
    """(rule, item) of every finding, in source order."""
    return [(f.rule, f.item) for f in findings(source, path)]


# ---------------------------------------------------------------------------
# Syntax


def test_comments_and_literals_are_not_code():
    source = """
        fn f() {
            let a = "x // y"; // tracing::warn!(%error)
            /* tracing::warn!(?err)
             */ let b = '"'; let c = r#"tracing::warn!(%e)"#;
            tracing::info!("%error {}", "?err");
        }
        // #[derive(Debug)] struct S { error: sqlx::Error }
    """
    assert summary(source) == []


def test_lifetimes_and_raw_identifiers_parse():
    source = """
        #[derive(Debug)]
        pub struct Field<'a> { r#type: &'a str, error: sqlx::Error }
        fn f<'a>(x: &'a str) -> char { tracing::warn!(%e); 'x' }
    """
    assert [(f.rule, f.item, f.detail) for f in findings(source)] == [
        ("R4", "Field", "field `error: sqlx::Error` is a raw driver error"),
        ("R6", "f", "`%e` in a log macro"),
    ]


def test_a_file_the_grammar_does_not_parse_fails():
    with pytest.raises(UnparsableSource) as raised:
        findings("fn ok() {}\nstruct S { a: u8 \nfn broken( {}\n")
    assert raised.value.path == "crates/x/src/lib.rs"
    assert "cannot parse" in str(raised.value)


# ---------------------------------------------------------------------------
# R2


def test_r2_interpolated_tuple_source_fails():
    source = """
        #[derive(Debug, thiserror::Error)]
        pub enum CacheError {
            #[error("redis failed: {0}")]
            Redis(#[from] RedisClientError),
        }
    """
    assert summary(source) == [("R2", "CacheError::Redis")]


def test_r2_named_source_with_format_spec_and_implicit_source_fail():
    source = """
        #[derive(Debug, thiserror::Error)]
        pub enum SyncError {
            #[error("sync failed: {source:?}")]
            Explicit { #[source] source: std::io::Error },
            #[error("{} failed: {source}", path.display())]
            Implicit { path: PathBuf, source: std::io::Error },
        }
    """
    assert summary(source) == [("R2", "SyncError::Explicit"), ("R2", "SyncError::Implicit")]


def test_r2_extra_arguments_naming_the_source_fail():
    source = """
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
    assert summary(source) == [("R2", "OpenError::Dotted"), ("R2", "OpenError::Named"), ("R2", "OpenError::Bare")]


def test_r2_struct_error_interpolating_its_source_fails():
    source = """
        #[derive(Debug, thiserror::Error)]
        #[error("read failed: {source}")]
        pub struct ReadError { source: std::io::Error }
    """
    assert summary(source) == [("R2", "ReadError")]


def test_r2_fixed_text_transparent_escaped_braces_and_derived_values_pass():
    source = """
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
    assert summary(source) == []


def test_r2_comments_inside_the_error_attribute_and_doc_comments_between_attributes():
    source = """
        #[derive(Debug, thiserror::Error)]
        pub enum DocError {
            /// The cause, printed twice.
            #[error("failed: {0}" /* the source */)]
            Io(#[source] std::io::Error),
        }
    """
    assert summary(source) == [("R2", "DocError::Io")]


# ---------------------------------------------------------------------------
# R3


def test_r3_message_strings_in_public_error_types_fail():
    source = """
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
    assert summary(source) == [
        ("R3", "ConfigError::InvalidValue"),
        ("R3", "ConfigError::Store"),
        ("R3", "ConfigError::Value"),
        ("R3", "ConfigError::Detail"),
    ]


def test_r3_kind_message_struct_fails_on_the_type():
    source = """
        #[derive(Debug, thiserror::Error)]
        #[error("csrf {kind:?}: {message}")]
        pub struct CsrfError { kind: CsrfErrorKind, message: String }
    """
    assert summary(source) == [("R3", "CsrfError")]


def test_r3_hand_written_display_assumes_an_unnamed_string_is_printed():
    source = """
        #[derive(Debug)]
        pub enum XmlError { InvalidXml(String), Io(std::io::Error) }
    """
    assert summary(source) == [("R3", "XmlError::InvalidXml")]


def test_r3_identifiers_static_text_and_private_types_pass():
    source = """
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
    assert summary(source) == []


def test_r3_generic_error_types_and_where_clauses():
    source = """
        #[derive(Debug, thiserror::Error)]
        pub enum StepError<E: std::error::Error + 'static, const N: usize = 4>
        where
            E: Send,
        {
            #[error("step {0} failed")]
            Step(String, [u8; N]),
            #[error("inner")]
            Inner(#[source] E),
        }
        #[derive(Debug, thiserror::Error)]
        #[error("{message}")]
        pub struct WrapError<F> where F: Fn(&str) -> bool { message: String, filter: F }
    """
    assert summary(source) == [("R3", "StepError::Step"), ("R3", "WrapError")]


def test_r3_type_identifier_fields_pass_only_on_their_type():
    source = """
        #[derive(Debug, thiserror::Error)]
        pub enum {name} {
            #[error("redis {found} is too old, policy {policy}")]
            RedisVersionUnsupported { found: String, policy: String },
        }
    """
    assert summary(source.replace("{name}", "GcraStartupError")) == []
    assert summary(source.replace("{name}", "OtherStartupError")) == [
        ("R3", "OtherStartupError::RedisVersionUnsupported")
    ]
    source = """
        #[derive(Debug, thiserror::Error)]
        pub enum ForgeMigrationsAssemblyError {
            #[error("entry {entry} of {domain}: {reason}")]
            InvalidEntryName { domain: ReverseDns, entry: String, reason: String },
        }
    """
    assert summary(source) == [("R3", "ForgeMigrationsAssemblyError::InvalidEntryName")]


# ---------------------------------------------------------------------------
# R4


def test_r4_raw_driver_errors_fail_through_paths_aliases_modules_and_globs():
    source = """
        use sea_orm::{DbErr, EntityTrait};
        use lettre::transport::smtp::Error as SmtpError;
        use lettre::transport::smtp;
        use redis::*;

        #[derive(Debug)]
        pub enum MigrationError { History(#[source] DbErr), Full(sea_orm::DbErr) }
        #[derive(Debug)]
        struct Delivery { error: SmtpError, other: smtp::Error, redis: RedisError }
    """
    assert summary(source) == [("R4", "MigrationError")] * 2 + [("R4", "Delivery")] * 3


def test_r4_secret_fields_fail_and_look_alikes_pass():
    source = """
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
    assert summary(source) == [("R4", "MailRuntimeSettings")] * 4


def test_r4_hand_written_debug_callbacks_and_unimported_names_pass():
    source = """
        pub struct Settings { password: String, error: sea_orm::DbErr }
        impl fmt::Debug for Settings { fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { Ok(()) } }
        #[derive(Debug)]
        struct Derived { compute: fn(&QueryResult) -> Result<Vec<u8>, sea_orm::DbErr> }
        #[derive(Debug)]
        struct Local { error: DbErr }
    """
    assert summary(source) == []


def test_r4_a_container_with_a_callback_still_holds_a_driver_error():
    source = """
        #[derive(Debug)]
        struct State { result: Result<fn(), sqlx::Error> }
        #[derive(Debug)]
        struct Hooks {
            on_error: Option<Box<dyn Fn(&sqlx::Error) -> bool + Send>>,
            compute: &'static dyn Fn() -> Result<(), sqlx::Error>,
            handlers: Vec<fn(sqlx::Error)>,
        }
    """
    assert summary(source) == [("R4", "State")]


@pytest.mark.parametrize(
    ("first", "second", "expected"),
    [("std::io::Error", "sqlx::Error", []), ("sqlx::Error", "std::io::Error", [("R4", "State")])],
)
def test_r4_imports_inside_test_code_do_not_rebind_production_names(first, second, expected):
    source = f"""
        use {first};
        #[derive(Debug)]
        struct State {{ error: Error }}
        #[cfg(test)]
        mod tests {{
            use {second};
        }}
        #[cfg(test)]
        use {second} as Error;
    """
    assert summary(source) == expected


def test_r4_imports_are_scoped_to_their_module_and_block():
    # The lexical scanner merged every `use` of a file into one table: the inner import hid the
    # outer one, so the outer struct passed and the inner one failed.
    source = """
        use sqlx::Error;
        #[derive(Debug)]
        struct Outer { error: Error }
        mod inner {
            use std::io::Error;
            #[derive(Debug)]
            struct Inner { error: Error }
            mod deeper {
                #[derive(Debug)]
                struct NoImport { error: Error }
            }
            fn local() {
                use sqlx::Error as Driver;
                #[derive(Debug)]
                struct InBlock { error: Driver, io: Error }
            }
        }
    """
    assert summary(source) == [("R4", "Outer"), ("R4", "InBlock")]


def test_r4_module_aliases_and_globs_of_parent_modules():
    source = """
        use sea_orm as orm;
        use lettre::transport::*;
        use sqlx::{self as db};
        #[derive(Debug)]
        struct Aliased { a: orm::DbErr, b: smtp::Error, c: db::error::Error, d: Box<std::sync::Mutex<orm::prelude::DbErr>> }
    """
    assert summary(source) == [("R4", "Aliased")] * 4


def test_r4_an_explicit_import_shadows_a_glob_import():
    source = """
        use redis::*;
        use std::io::Error as RedisError;
        #[derive(Debug)]
        struct IoFailure(RedisError);
        mod other {
            use redis::*;
            #[derive(Debug)]
            struct Glob(RedisError);
        }
    """
    assert summary(source) == [("R4", "Glob")]


def test_r4_and_r3_skip_test_only_tuple_fields():
    source = """
        #[derive(Debug)]
        struct Wrapper(#[cfg(test)] sea_orm::DbErr, u8);
        #[derive(Debug)]
        pub struct WrapError(#[cfg(test)] u8, String);
    """
    found = findings(source)
    assert [(f.rule, f.item, f.detail) for f in found] == [("R3", "WrapError", "message String field(s) 0")]


def test_r4_generic_structs_with_bounds_before_the_body():
    # A `where F: Fn(&str)` before the body made the lexical scanner read `(&str)` as the fields.
    source = """
        #[derive(Debug)]
        pub struct Holder<F, const N: usize> where F: Fn(&str) -> Result<(), sqlx::Error> {
            filter: F,
            error: Option<sqlx::Error>,
            raw: [u8; N],
        }
        #[derive(Debug)]
        pub struct Defaulted<E = std::io::Error> { error: E }
    """
    assert summary(source) == [("R4", "Holder")]


def test_r4_test_only_fields_and_variants_are_skipped():
    source = """
        #[derive(Debug)]
        struct State {
            #[cfg(test)]
            injected: Option<sqlx::Error>,
            count: u32,
        }
        #[derive(Debug)]
        enum Event {
            #[cfg(test)]
            Injected(sqlx::Error),
            Done,
        }
    """
    assert summary(source) == []


def test_r4_operator_detail_outside_the_startup_paths_fails_and_names_the_function():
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
        fn direct(error: &ConfigCoreError) -> String {
            error.operator_detail().to_string()
        }
        """
    )
    assert [(f.rule, f.item, f.line) for f in found] == [
        ("R4", "Handler::respond", 4),
        ("R4", "log_it", 9),
        ("R4", "direct", 12),
    ]
    assert "operator_detail" in found[0].detail


def test_r4_operator_detail_accessors_definitions_paths_test_code_and_startup_files_pass():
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
        fn field_only(error: &Report) -> &str { error.operator_detail }
        #[cfg(test)]
        mod tests {
            fn detail(error: &ForgeMigrationsError) -> String { error.operator_detail().to_string() }
        }
    """
    assert findings(source) == []
    startup = 'fn run() { eprintln!("{}", error.operator_detail()); }\n'
    for path in sorted(OPERATOR_DETAIL_CALLERS):
        assert findings(startup, path) == []
    assert summary(startup, "templates/aster-service-actix/src/api/mod.rs") == [("R4", "run")]


def test_templates_get_only_the_operator_detail_rule():
    source = """
        fn k() { tracing::warn!(error = %error); eprintln!("{}", error.operator_detail()); }
        #[derive(Debug, thiserror::Error)]
        pub enum AppError { #[error("{0}")] Database(String) }
    """
    assert summary(source, "templates/s/src/api.rs") == [("R4", "k")]


# ---------------------------------------------------------------------------
# R6


def test_r6_display_logging_fails_and_names_the_enclosing_function():
    source = """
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
    assert [(f.rule, f.item, f.line) for f in findings(source)] == [
        ("R6", "Worker::run", 5),
        ("R6", "Worker::run", 8),
        ("R6", "Worker::run", 9),
        ("R6", "free", 14),
    ]


def test_r6_error_objects_fields_strings_comments_and_non_log_code_pass():
    source = """
        fn f() {
            tracing::warn!(error = &error as &dyn std::error::Error, "failed");
            tracing::warn!(kind = %error.kind(), "failed: %error");
            // tracing::warn!(error = %error);
            let text = error.to_string();
            let ratio = total % e;
            format!("{}", %error);
        }
    """
    assert summary(source) == []


def test_r6_trait_impls_name_the_implementing_type():
    source = """
        mod inner {
            impl<'a> crate::Sink for &'a Writer {
                fn flush(&self) { tracing::warn!(%error); }
            }
        }
    """
    assert [f.item for f in findings(source)] == ["inner::Writer::flush"]


def test_r6_inside_other_macros_and_macro_rules_bodies():
    source = """
        fn run() {
            tokio::select! {
                _ = tick => { aster_forge_logging::warn!(error = %error, "tick"); }
            }
        }
        macro_rules! report {
            ($e:expr) => { tracing::error!(e = ?err, "failed") };
        }
    """
    assert [(f.rule, f.item, f.line) for f in findings(source)] == [("R6", "run", 4), ("R6", "-", 8)]


def test_r6_nested_inline_modules_and_generic_impls_name_the_full_path():
    source = """
        mod outer {
            mod inner {
                impl<S: Store<Item = Vec<u8>>> Cache<S> where S: Send {
                    fn evict(&self) { warn!(%e); }
                }
            }
        }
    """
    assert [f.item for f in findings(source)] == ["outer::inner::Cache::evict"]


# ---------------------------------------------------------------------------
# R7


def test_r7_non_exhaustive_error_enums_fail():
    source = """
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
    assert summary(source) == [("R7", "StoreError"), ("R7", "FieldProblem"), ("R7", "Phase")]


def test_r7_unsuffixed_public_enum_needs_a_signed_entry():
    source = """
        #[derive(Debug, Clone, Copy)]
        #[non_exhaustive]
        pub enum Refusal { Capacity }
        #[non_exhaustive]
        enum Private { A }
        #[non_exhaustive]
        pub struct Settings { a: u8 }
    """
    assert summary(source) == [("R7", "Refusal")]


def test_r7_a_signed_enum_passes(monkeypatch):
    source = """
        #[derive(Debug, Clone, Copy)]
        #[non_exhaustive]
        pub enum Refusal { Capacity }
    """
    monkeypatch.setattr(rules, "R7_NON_EXHAUSTIVE_ALLOWED", {("crates/x/src/lib.rs", "Refusal"): "a reason"})
    assert summary(source) == []


def test_r7_a_stale_entry_fails(monkeypatch):
    monkeypatch.setattr(rules, "R7_NON_EXHAUSTIVE_ALLOWED", {("crates/x/src/lib.rs", "Gone"): "a reason"})
    assert [(f.rule, f.item, f.detail) for f in rules.r7_stale_entries(set())] == [
        ("R7", "Gone", "stale R7_NON_EXHAUSTIVE_ALLOWED entry; remove it (the table only shrinks)")
    ]
    # An entry the scan still matches is not stale.
    assert rules.r7_stale_entries({("crates/x/src/lib.rs", "Gone")}) == []


def test_r7_file_findings_report_the_public_unsuffixed_enum_keys():
    source = """
        #[derive(Debug, Clone, Copy)]
        #[non_exhaustive]
        pub enum Refusal { Capacity }
        #[non_exhaustive]
        enum Private { A }
        #[non_exhaustive]
        pub struct Settings { a: u8 }
    """
    found, _modules, keys = file_findings("crates/x/src/lib.rs", textwrap.dedent(source))
    assert [(f.rule, f.item) for f in found] == [("R7", "Refusal")]
    assert keys == {("crates/x/src/lib.rs", "Refusal")}


# ---------------------------------------------------------------------------
# Test code

VIOLATION = """
    #[derive(Debug)]
    pub struct Settings { password: String }
    fn f() { tracing::warn!(error = %error); }
"""


def test_test_items_and_test_only_cfgs_are_skipped():
    source = """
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
        mod inline {
            #![cfg(test)]
            fn inner() { tracing::warn!(error = %error); }
        }
        #[cfg(any(test, all(test, unix)))]
        fn either() { tracing::warn!(error = %error); }
    """
    assert summary(source) == []


def test_cfg_that_holds_outside_tests_is_scanned():
    source = """
        #[cfg(any(test, feature = "test-support"))]
        fn helper() { tracing::warn!(error = %error); }
        #[cfg(not(test))]
        fn shipped() { tracing::warn!(error = %error); }
    """
    assert summary(source) == [("R6", "helper"), ("R6", "shipped")]


@pytest.mark.parametrize(
    "path",
    [
        "crates/x/src/tests.rs",
        "crates/x/src/store/tests.rs",
        "crates/x/src/lock_tests.rs",
        "crates/x/src/test_support.rs",
        "crates/x/src/test_support/mod.rs",
        "crates/x/tests/sqlite.rs",
        "crates/x/benches/parse.rs",
        "crates/x/examples/demo.rs",
        "crates/x/fuzz/fuzz_targets/parse.rs",
    ],
)
def test_test_paths_and_test_files_are_skipped(path, tmp_path):
    files = {"crates/x/Cargo.toml": '[package]\nname = "x"\n', path: VIOLATION}
    git_repository(tmp_path, files)
    assert repository_findings(tmp_path) == ([], 0)


def test_files_with_an_inner_cfg_test_are_skipped():
    assert findings("//! Doc.\n#![cfg(test)]\n" + VIOLATION) == []
    assert len(findings(VIOLATION)) == 2


# ---------------------------------------------------------------------------
# Repository


def git_repository(root, files):
    for name, text in files.items():
        (root / name).parent.mkdir(parents=True, exist_ok=True)
        (root / name).write_text(textwrap.dedent(text))
    subprocess.run(["git", "init", "-q"], cwd=root, check=True)
    subprocess.run(["git", "add", "."], cwd=root, check=True)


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
    "templates/s/tests/startup.rs": 'fn m() { eprintln!("{}", error.operator_detail()); }\n',
    "templates/s/src/lib.rs": "mod api;\n#[cfg(test)]\nmod helpers;\n",
    "templates/s/src/helpers.rs": 'fn n() { eprintln!("{}", error.operator_detail()); }\n',
}


def test_scans_tracked_library_files_and_skips_test_modules_and_test_crates(tmp_path):
    git_repository(tmp_path, FILES)
    found, scanned = repository_findings(tmp_path)
    # The template is scanned for `operator_detail` reads only: its errors are the product's.
    assert sorted(f.key for f in found) == [
        "crates/a/src/lib.rs:f:R6",
        "crates/a/src/store.rs:g:R6",
        "templates/s/src/api.rs:k:R4",
    ]
    # A test-only module the template declares is skipped like a crate's.
    assert scanned == 5


def test_test_only_modules_inside_inline_modules_resolve_under_their_parents(tmp_path):
    files = {
        "crates/a/Cargo.toml": FILES["crates/a/Cargo.toml"],
        "crates/a/src/lib.rs": """
            mod helpers;
            mod production {
                #[cfg(test)]
                mod helpers;
            }
            #[cfg(test)]
            mod support {
                mod fixtures;
            }
        """,
        "crates/a/src/helpers.rs": "fn shipped() { tracing::warn!(error = %error); }\n",
        "crates/a/src/production/helpers.rs": "fn test_only() { tracing::warn!(error = %error); }\n",
        "crates/a/src/support/fixtures.rs": "fn fixture() { tracing::warn!(error = %error); }\n",
    }
    git_repository(tmp_path, files)
    found, scanned = repository_findings(tmp_path)
    assert [f.key for f in found] == ["crates/a/src/helpers.rs:shipped:R6"]
    assert scanned == 2


def test_modules_a_test_only_file_declares_are_skipped(tmp_path):
    files = {
        "crates/a/Cargo.toml": FILES["crates/a/Cargo.toml"],
        "crates/a/src/lib.rs": "mod support;\n",
        "crates/a/src/support.rs": "#![cfg(test)]\nmod child;\nmod nested { mod deeper; }\n",
        "crates/a/src/support/child.rs": "fn c() { tracing::warn!(error = %error); }\n",
        "crates/a/src/support/nested/deeper.rs": "fn d() { tracing::warn!(error = %error); }\n",
    }
    git_repository(tmp_path, files)
    found, scanned = repository_findings(tmp_path)
    assert found == []
    assert scanned == 2


def test_main_reports_every_finding_with_file_line_and_rule(tmp_path, capsys):
    git_repository(tmp_path, FILES)
    assert guard.main(["--root", str(tmp_path)]) == 1
    stderr = capsys.readouterr().err
    assert "crates/a/src/lib.rs:5: R6 f: `%error`" in stderr
    assert "AGENTS.md" in stderr
    assert "crates/a/src/store.rs:1: R6 g" in stderr
    assert "templates/s/src/api.rs:2: R4 k: `.operator_detail()`" in stderr
    assert "3 error-type convention problem(s)" in stderr


def test_main_passes_a_clean_repository(tmp_path, capsys):
    clean = {
        name: text
        for name, text in FILES.items()
        if name.startswith("crates/a/") and name.endswith((".toml", "helpers.rs"))
    }
    clean["crates/a/src/lib.rs"] = "#[cfg(test)]\nmod helpers;\n"
    git_repository(tmp_path, clean)
    assert guard.main(["--root", str(tmp_path)]) == 0
    assert "error types: 1 files follow" in capsys.readouterr().out


def test_main_fails_on_a_file_the_grammar_does_not_parse(tmp_path, capsys):
    git_repository(tmp_path, {**FILES, "crates/a/src/store.rs": "fn g( {\n"})
    assert guard.main(["--root", str(tmp_path)]) == 1
    assert "crates/a/src/store.rs:1: tree-sitter-rust cannot parse" in capsys.readouterr().err


# ---------------------------------------------------------------------------
# Check


def test_every_finding_is_an_error():
    site = Finding("crates/a/src/lib.rs", 3, "R6", "f", "`%error` in a log macro")
    errors = check([site._replace(line=9), site])
    assert len(errors) == 2
    assert errors[0].startswith("crates/a/src/lib.rs:3: R6 f: `%error` in a log macro; ")
    assert check([]) == []


@pytest.mark.parametrize(("name", "fields"), sorted(TYPE_IDENTIFIER_FIELDS.items()))
def test_the_type_allowances_name_error_types(name, fields):
    assert name.endswith(ERROR_SUFFIXES)
    assert fields
    assert not fields & MESSAGE_FIELDS


@pytest.mark.parametrize("path", sorted(OPERATOR_DETAIL_CALLERS))
def test_every_operator_detail_caller_is_a_tracked_file(path):
    assert (ROOT / path).is_file(), path


def test_real_repository_passes(monkeypatch):
    # The real signature table must match the real repository: every entry matches a scanned
    # enum (a stale one fails), and no unsigned enum hides there.
    monkeypatch.setattr(rules, "R7_NON_EXHAUSTIVE_ALLOWED", R7_NON_EXHAUSTIVE_ALLOWED)
    found, scanned = repository_findings(ROOT)
    assert scanned > 100
    assert check(found) == []
