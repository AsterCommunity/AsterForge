import importlib.util
from pathlib import Path

import pytest
from rust_syntax import first_error, parse

HERE = Path(__file__).resolve().parent

spec = importlib.util.spec_from_file_location("check_http_construction", HERE / "check-http-construction.py")
guard = importlib.util.module_from_spec(spec)
spec.loader.exec_module(guard)


@pytest.mark.parametrize(
    "source",
    [
        "fn f() { reqwest::Client::new(); }",
        "fn f() { reqwest :: blocking :: Client :: builder(); }",
        "use reqwest::{Client as Pool}; fn f() { Pool::new(); }",
        "use reqwest::ClientBuilder; fn f() { ClientBuilder::new(); }",
        "fn f() { reqwest::get(url); }",
        "fn f() { reqwest::blocking::get(url); }",
        "use reqwest as r; fn f() { r::get(url); }",
        "use reqwest as r; fn f() { r::blocking::get(url); }",
        "use reqwest::blocking as b; fn f() { b::get(url); }",
        "use reqwest::blocking; fn f() { blocking::get(url); }",
        "use reqwest::{self as r, blocking as b}; fn f() { r::get(url); b::get(url); }",
        "use reqwest::{blocking as b}; fn f() { b::get(url); }",
        "use reqwest as r; use r::Client as Pool; fn f() { Pool::new(); }",
        "use reqwest::{get as fetch}; fn f() { fetch(url); }",
        'fn f() { let q = \'"\'; let c = reqwest::Client::new(); let s = "x"; }',
        "fn f<'a>(x: &'a str) { reqwest::Client::new(); }",
        'fn f() { let raw = r###"literal " quoted"###; reqwest::Client::new(); }',
        # Calls inside macro arguments are seen too.
        "fn f() { assert!(reqwest::Client::builder().build().is_ok()); }",
        "fn f() { tokio::spawn(async move { r::get(url).await }); } use reqwest as r;",
        # Qualified paths name the type before the constructor.
        "fn f() { <reqwest::Client>::new(); }",
        "fn f() { let c = <reqwest::Client as Default>::default(); }",
        "fn f() { assert!(<reqwest::blocking::Client>::builder().build().is_ok()); }",
        # A free call through a glob import is still reqwest's.
        "use reqwest::*; fn f() { get(url); }",
        # An import inside a function body or module applies there.
        "mod inner { use reqwest::blocking as b; fn f() { b::get(url); } }",
    ],
)
def test_raw_constructors_calls_and_imports_fail(source):
    assert guard.violations(source)


@pytest.mark.parametrize(
    "source",
    [
        "// reqwest::Client::new()",
        'fn f() { let message = "reqwest::Client::new()"; }',
        "fn f() { HttpClient::builder(); }",
        "fn f() { RemoteStorageClient::new(); }",
        "fn f() { ClientConfig::new(); }",
        "use reqwest::blocking as b; fn f() { let value = 1; }",
        "use unrelated as b; fn f() { b::get(url); }",
        'fn f() { let q = \'"\'; let s = "reqwest::Client::new()"; }',
        'fn f() { let s = r##"reqwest::get(url)"##; }',
        "/* reqwest::get(url) /* nested */ reqwest::Client::new() */",
        "use reqwest::header::HeaderMap; fn f() { HeaderMap::new(); }",
        # A method named like reqwest's free function is not that function, glob import or not.
        "use reqwest::*; fn f(map: &Map) { map.get(&key); }",
        "use reqwest::blocking::*; fn f(cache: &Cache) { let v = cache.get(&key).await; }",
        "use reqwest::*; fn f(map: &Map) { assert!(map.get(&key).is_some()); }",
        # A generic argument followed by a path is not a qualified path.
        "fn f() { let v: Vec<Client> = Vec::<Client>::new(); }",
        # An alias in one module does not leak into a sibling.
        "mod a { use reqwest as r; } mod b { use other as r; fn f() { r::get(url); } }",
    ],
)
def test_comments_literals_and_other_clients_pass(source):
    assert guard.violations(source) == []


def test_lines_and_expressions_are_reported():
    source = "use reqwest as r;\nfn f() {\n    r::get(url);\n    reqwest::Client::new();\n}\n"
    assert guard.violations(source) == [(3, "r::get("), (4, "reqwest::Client::new(")]


def test_the_repository_passes_and_templates_are_rendered():
    sources = guard.tracked_sources(guard.ROOT)
    assert guard.ALLOWED not in sources
    # Rendered, the template's sources are Rust the grammar parses.
    templates = [name for name in sources if name.startswith("templates/")]
    assert templates
    assert [name for name in templates if first_error(parse(sources[name]))] == []
    found = {name: guard.violations(source) for name, source in sources.items()}
    assert {name: sites for name, sites in found.items() if sites} == {}
