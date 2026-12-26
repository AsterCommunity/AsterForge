#!/usr/bin/env python3
"""Compile real isolated consumers; reject accidental feature/dependency leakage.

test-http-crypto-features.py [<package>...]   (default: every section)
"""

import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
ENV = dict(os.environ, CARGO_TARGET_DIR=os.environ.get("CARGO_TARGET_DIR", str(ROOT / "target")))
HTTP_TLS = ["rustls-aws-lc-rs", "native-tls", "native-tls-vendored"]
HTTP_NON_TLS = ["json", "form", "query", "multipart", "stream", "blocking", "http2", "charset", "system-proxy"]
HTTP = HTTP_NON_TLS + HTTP_TLS
CRYPTO = ["password", "sha256", "hmac", "master-key", "secret-envelope-format", "secret-envelope"]


def cargo(path, args, features=(), failure=None):
    """Run Cargo in an isolated consumer and check the expected outcome."""
    cmd = ["cargo", *args, "--manifest-path", str(path / "Cargo.toml")]
    if os.environ.get("FORGE_FEATURE_TEST_OFFLINE"):
        cmd += ["--offline"]
    if features:
        cmd += ["--features", ",".join(features)]
    result = subprocess.run(cmd, env=ENV, text=True, capture_output=True)
    if failure:
        assert result.returncode and failure in result.stderr, result.stdout + result.stderr
    elif result.returncode:
        raise RuntimeError(result.stdout + result.stderr)
    return result.stdout


def fixture(path, kind, features):
    """Create a consumer workspace with explicit feature forwarding."""
    path.mkdir()
    (path / "src").mkdir()
    crate = f"aster_forge_{kind}"
    manifest = f'''[workspace]
[package]
name = "{kind}-feature-consumer"
version = "0.0.0"
edition = "2024"
[features]
'''
    for feature in features:
        forwards = [f"{crate}/{feature}"]
        if feature == "stream":
            forwards.append("dep:futures-util")
        manifest += f"{feature} = {json.dumps(forwards)}\n"
    manifest += f"""[dependencies]
{crate} = {{ path = {json.dumps(str(ROOT / "crates" / crate))}, default-features = false }}
"""
    if kind == "http":
        manifest += """reqwest = { version = "0.13", default-features = false }
futures-util = { version = "0.3", default-features = false, features = ["std"], optional = true }
"""
    (path / "Cargo.toml").write_text(manifest)
    source = (ROOT / "scripts" / "fixtures" / f"{kind}-feature-consumer.rs").read_text()
    (path / "src/main.rs").write_text(source)
    return source


def resolved(path, features):
    """The packages the consumer builds on any target (normal and build edges), with their features.

    From `cargo tree`, not `cargo metadata`: the metadata resolve activates the optional dependency
    behind a weak feature (`aster_forge_redis?/rustls-aws-lc-rs`, `sqlx?/tls-native-tls`) even when
    nothing enables it, so it lists packages that no build compiles.
    """
    tree = cargo(path, ["tree", "-e", "normal,build", "--target", "all", "--prefix", "none", "-f", "{p}|{f}"], features)
    packages = {}
    for line in filter(None, tree.splitlines()):
        package, enabled = line.removesuffix(" (*)").rsplit("|", 1)
        # A package built for both the host and the target has one line per feature set.
        packages.setdefault(package.split(" ")[0], set()).update(filter(None, enabled.split(",")))
    return packages


def negative(path, source, expression, diagnostic):
    """Verify a disabled API fails compilation with the intended diagnostic."""
    (path / "src/main.rs").write_text(f"fn main() {{ {expression}; }}\n")
    cargo(path, ["check"], failure=diagnostic)
    (path / "src/main.rs").write_text(source)


def http_consumers(base):
    """Each HTTP feature alone and together, cross-feature interactions, TLS isolation, disabled APIs."""
    http = base / "http"
    http_source = fixture(http, "http", HTTP)
    # Every feature alone, and everything with each TLS backend (one per crate, #166).
    for selected in [[], *[[f] for f in HTTP], *[[*HTTP_NON_TLS, tls] for tls in HTTP_TLS]]:
        cargo(http, ["run"], selected)
        print(f"PASS http: {','.join(selected) or 'none'}", flush=True)
    for selected in [
        ["json", "form"],
        ["form", "query"],
        ["multipart", "stream"],
        ["blocking", "rustls-aws-lc-rs"],
        ["http2", "rustls-aws-lc-rs"],
        ["charset", "json"],
        ["system-proxy", "native-tls"],
    ]:
        cargo(http, ["run"], selected)
    print("PASS http: 7 cross-feature interactions", flush=True)
    # Two backends in one crate fail to compile there (#166).
    cargo(http, ["check"], ["rustls-aws-lc-rs", "native-tls"], failure="mutually exclusive")
    print("PASS http: two TLS backends are a compile error", flush=True)
    minimal = resolved(http, ["json", "rustls-aws-lc-rs"])
    forbidden = {
        "form",
        "query",
        "multipart",
        "stream",
        "charset",
        "http2",
        "system-proxy",
        "default-tls",
        "default",
        "native-tls",
    }
    assert not minimal["reqwest"] & forbidden, minimal["reqwest"]
    assert (
        not {"serde_urlencoded", "mime_guess", "encoding_rs", "native-tls", "openssl", "futures-executor"}
        & minimal.keys()
    ), minimal.keys()
    # The provider reaches rustls itself, so rustls derives its process default from its features
    # and nothing installs one (the fixture installs none, RFC 0003 rule 5).
    aws = resolved(http, ["rustls-aws-lc-rs"])
    assert "aws_lc_rs" in aws["rustls"] and "ring" not in aws["rustls"], aws["rustls"]
    native = resolved(http, ["native-tls"])
    assert not {"aws-lc-rs", "aws-lc-sys", "ring", "rustls"} & native.keys()
    vendored = resolved(http, ["native-tls-vendored"])
    assert {"openssl", "openssl-sys", "openssl-src"} <= vendored.keys(), vendored.keys()
    system_proxy = resolved(http, ["system-proxy"])
    assert "client-proxy-system" in system_proxy.get("hyper-util", set())
    http2 = resolved(http, ["http2"])
    assert {"reqwest", "h2", "hyper", "hyper-util"} <= http2.keys()
    assert "http2" in http2["reqwest"]
    assert "http2" in http2["hyper"] and "http2" in http2["hyper-util"]
    charset = resolved(http, ["charset"])
    assert "encoding_rs" in charset
    for method, argument in [("json", "&[1]"), ("form", '&[("a", "b")]'), ("query", '&[("a", "b")]')]:
        negative(
            http,
            http_source,
            f'let _ = aster_forge_http::HttpClient::builder().build().unwrap().get("http://example.invalid/").{method}({argument})',
            f"no method named `{method}`",
        )
    negative(
        http,
        http_source,
        'let _ = aster_forge_http::HttpClient::builder().build().unwrap().get("http://example.invalid/").multipart(())',
        "no method named `multipart`",
    )
    negative(http, http_source, "let _ = |r: reqwest::Response| r.bytes_stream()", "no method named `bytes_stream`")
    negative(
        http,
        http_source,
        "let _ = aster_forge_http::HttpClient::builder().build_blocking()",
        "no method named `build_blocking`",
    )
    negative(
        http,
        http_source,
        "let _ = aster_forge_http::HttpClient::builder().add_root_certificate(())",
        "no method named `add_root_certificate`",
    )
    # No runtime TLS selection exists (#166).
    negative(
        http,
        http_source,
        "let _ = aster_forge_http::HttpClient::builder().tls_backend(())",
        "no method named `tls_backend`",
    )
    mixed_provider_consumer(base)
    default_has_no_ring(base, "http")


def default_has_no_ring(base, kind):
    """A driver crate's default build (rustls with aws-lc-rs) has no ring (RFC 0003)."""
    consumer = base / f"{kind}-default"
    consumer.mkdir()
    (consumer / "src").mkdir()
    (consumer / "src/main.rs").write_text("fn main() {}\n")
    crate = f"aster_forge_{kind}"
    (consumer / "Cargo.toml").write_text(f'''[workspace]
[package]
name = "{kind}-default-consumer"
version = "0.0.0"
edition = "2024"
[dependencies]
{crate} = {{ path = {json.dumps(str(ROOT / "crates" / crate))} }}
''')
    deps = resolved(consumer, [])
    assert "ring" not in deps, deps.keys()
    assert "aws-lc-rs" in deps and deps["aster_forge_tls"] == {"aws-lc-rs"}, deps.get("aster_forge_tls")
    print(f"PASS {kind}: the default build is rustls with aws-lc-rs and has no ring", flush=True)


def mixed_provider_consumer(base):
    """A second rustls crypto provider in one product fails to compile in aster_forge_tls (#166).

    A third-party dependency that enables rustls's ring provider (which Forge does not support)
    next to Forge's aws-lc-rs fails aster_forge_tls's compile-time probe with E0659 (RFC 0003
    rule 5): rustls would derive no process default, and redis-rs would panic at run time. This
    also pins the rustls module name the probe relies on.
    """
    mixed = base / "mixed-provider-aws-lc-rs-plus-third-party-ring"
    mixed.mkdir()
    (mixed / "src").mkdir()
    (mixed / "src/main.rs").write_text("fn main() {}\n")
    # A third-party crate enabling ring, modeled by a direct rustls dependency.
    (mixed / "Cargo.toml").write_text(f"""[workspace]
[package]
name = "mixed-provider-consumer"
version = "0.0.0"
edition = "2024"
[dependencies]
aster_forge_http = {{ path = {json.dumps(str(ROOT / "crates/aster_forge_http"))} }}
rustls = {{ version = "0.23", default-features = false, features = ["ring"] }}
""")
    cargo(mixed, ["check"], failure="`ring` is ambiguous")
    print("PASS a third-party ring provider next to aws-lc-rs is a compile error", flush=True)
    # `custom-provider` is an empty toggle inside rustls: it leaves the public modules in place,
    # so the probe cannot see it. Pins the feature name the detection command in the probe docs
    # relies on, and that there is no compile-time rejection today (A08-4, #249).
    custom = base / "rustls-custom-provider"
    custom.mkdir()
    (custom / "src").mkdir()
    (custom / "src/main.rs").write_text("fn main() {}\n")
    (custom / "Cargo.toml").write_text(f"""[workspace]
[package]
name = "rustls-custom-provider-consumer"
version = "0.0.0"
edition = "2024"
[dependencies]
aster_forge_http = {{ path = {json.dumps(str(ROOT / "crates" / "aster_forge_http"))} }}
rustls = {{ version = "0.23", default-features = false, features = ["custom-provider"] }}
""")
    cargo(custom, ["check"])
    custom_deps = resolved(custom, [])
    assert "custom-provider" in custom_deps["rustls"], custom_deps["rustls"]
    print("PASS rustls custom-provider builds and is visible in cargo tree", flush=True)


def mail_consumers(base):
    """Mail's SMTP TLS backend (#166, #163): each alone and none build, the dependency tree carries
    only aws-lc-rs and lettre's webpki roots under rustls, backends may differ across driver crates,
    and the default build has no ring."""
    mail = base / "mail"
    mail.mkdir()
    (mail / "src").mkdir()
    (mail / "src/main.rs").write_text("fn main() {}\n")
    (mail / "Cargo.toml").write_text(f"""[workspace]
[package]
name = "mail-feature-consumer"
version = "0.0.0"
edition = "2024"
[features]
rustls-aws-lc-rs = ["aster_forge_mail/rustls-aws-lc-rs"]
native-tls = ["aster_forge_mail/native-tls"]
[dependencies]
aster_forge_mail = {{ path = {json.dumps(str(ROOT / "crates/aster_forge_mail"))}, default-features = false }}
""")
    for selected in [[], ["rustls-aws-lc-rs"], ["native-tls"]]:
        cargo(mail, ["check"], selected)
        print(f"PASS mail: {','.join(selected) or 'none'}", flush=True)
    cargo(mail, ["check"], ["rustls-aws-lc-rs", "native-tls"], failure="mutually exclusive")
    print("PASS mail: two TLS backends are a compile error", flush=True)
    deps = resolved(mail, ["rustls-aws-lc-rs"])
    # Never lettre's `rustls-tls` (which forces ring), and the webpki roots it bundled.
    assert "rustls-tls" not in deps["lettre"] and "webpki-roots" in deps["lettre"], deps["lettre"]
    assert "aws_lc_rs" in deps["rustls"] and "ring" not in deps["rustls"], deps["rustls"]
    native = resolved(mail, ["native-tls"])
    assert not {"rustls", "aws-lc-rs", "aws-lc-sys", "ring"} & native.keys(), native.keys()
    none = resolved(mail, [])
    assert not {"rustls", "native-tls", "aws-lc-rs", "ring"} & none.keys(), none.keys()
    print("PASS mail: each backend reaches only its own TLS stack, and none reaches none", flush=True)
    # Backends are per driver crate: http on rustls, mail on native TLS.
    mixed = base / "mail-mixed-backend"
    mixed.mkdir()
    (mixed / "src").mkdir()
    (mixed / "src/main.rs").write_text("fn main() {}\n")
    (mixed / "Cargo.toml").write_text(f"""[workspace]
[package]
name = "mail-mixed-backend-consumer"
version = "0.0.0"
edition = "2024"
[dependencies]
aster_forge_http = {{ path = {json.dumps(str(ROOT / "crates/aster_forge_http"))} }}
aster_forge_mail = {{ path = {json.dumps(str(ROOT / "crates/aster_forge_mail"))}, default-features = false, features = ["native-tls"] }}
""")
    cargo(mixed, ["check"])
    print("PASS mail: mixed-backend builds", flush=True)
    default_has_no_ring(base, "mail")


def crypto_consumers(base):
    """Every crypto feature combination, dependency isolation and disabled APIs."""
    crypto = base / "crypto"
    crypto_source = fixture(crypto, "crypto", CRYPTO)
    for selected in [[], *[[f] for f in CRYPTO], CRYPTO]:
        cargo(crypto, ["run"], selected)
        print(f"PASS crypto: {','.join(selected) or 'none'}", flush=True)
    for mask in range(1 << len(CRYPTO)):
        selected = [feature for index, feature in enumerate(CRYPTO) if mask & (1 << index)]
        cargo(crypto, ["run"], selected)
    print(f"PASS crypto: all {1 << len(CRYPTO)} feature combinations", flush=True)
    for feature, absent in [
        ("password", {"aes-gcm", "hkdf", "hmac", "sha1", "sha2"}),
        ("sha256", {"argon2", "aes-gcm", "hkdf", "hmac", "sha1"}),
        ("hmac", {"argon2", "aes-gcm", "hkdf", "rand"}),
        ("master-key", {"argon2", "aes-gcm", "base64", "sha1"}),
        ("secret-envelope-format", {"argon2", "aes-gcm", "hkdf", "hmac", "rand", "sha1", "sha2", "zeroize"}),
        ("secret-envelope", {"argon2", "sha1"}),
    ]:
        deps = resolved(crypto, [feature])
        assert not absent & deps.keys(), (feature, absent & deps.keys())
    for function, args in [
        ("sha256_hex", 'b"test"'),
        ("hash_password", '"test"'),
        ("hmac_sign", 'aster_forge_crypto::HmacAlgorithm::Sha256, b"key", b"test"'),
        ("encrypt_secret", 'b"key", b"context", b"aad", b"test"'),
    ]:
        negative(
            crypto,
            crypto_source,
            f"let _ = aster_forge_crypto::{function}({args})",
            f"cannot find function `{function}`",
        )
    negative(crypto, crypto_source, 'let _ = aster_forge_crypto::TokenHash::of("t")', "TokenHash")
    negative(crypto, crypto_source, "let _ = aster_forge_crypto::Sha256Hasher::new()", "Sha256Hasher")
    negative(crypto, crypto_source, "let _ = aster_forge_crypto::HmacSha256Key::new(&[0; 32])", "HmacSha256Key")
    negative(crypto, crypto_source, "let _ = aster_forge_crypto::MasterKey::generate()", "MasterKey")
    negative(crypto, crypto_source, 'let _ = aster_forge_crypto::SecretContext::new("c")', "SecretContext")
    negative(crypto, crypto_source, 'let _ = aster_forge_crypto::SecretEnvelope::parse("")', "SecretEnvelope")


def external_auth_consumer(base):
    """A downstream external-auth consumer keeps reqwest and aster_forge_crypto to what it needs."""
    external = base / "external-auth"
    external.mkdir()
    (external / "src").mkdir()
    (external / "src/main.rs").write_text("fn main() {}\n")
    (external / "Cargo.toml").write_text(f"""[workspace]
[package]
name = "external-auth-feature-consumer"
version = "0.0.0"
edition = "2024"
[dependencies]
aster_forge_external_auth = {{ path = {json.dumps(str(ROOT / "crates/aster_forge_external_auth"))} }}
""")
    cargo(external, ["check"])
    external_deps = resolved(external, [])
    # An intermediate crate never chooses TLS: the default build has none (#166).
    assert not {"__tls", "__rustls", "native-tls"} & external_deps["reqwest"], external_deps["reqwest"]
    # aster_forge_tls is there for its shared error only, with no provider, and rustls is absent.
    assert not {"aws-lc-rs", "ring"} & external_deps.get("aster_forge_tls", set()), external_deps["aster_forge_tls"]
    assert not {"rustls", "native-tls", "aws-lc-rs", "ring"} & external_deps.keys(), external_deps.keys()
    assert (
        not {"form", "query", "multipart", "stream", "charset", "http2", "system-proxy"} & external_deps["reqwest"]
    ), external_deps["reqwest"]
    assert (
        external_deps["aster_forge_crypto"] <= {"sha256", "default"} and "sha256" in external_deps["aster_forge_crypto"]
    ), external_deps["aster_forge_crypto"]


def captcha_consumer(base):
    """A downstream captcha consumer builds each driver alone and keeps the other family out:
    the default build pulls neither the image renderer nor the HTTP client and chooses no TLS."""
    captcha = base / "captcha"
    captcha.mkdir()
    (captcha / "src").mkdir()
    (captcha / "src/main.rs").write_text("fn main() {}\n")
    (captcha / "Cargo.toml").write_text(f"""[workspace]
[package]
name = "captcha-feature-consumer"
version = "0.0.0"
edition = "2024"
[dependencies]
aster_forge_captcha = {{ path = {json.dumps(str(ROOT / "crates/aster_forge_captcha"))} }}
""")
    cargo(captcha, ["check"])
    default = resolved(captcha, [])
    assert "captcha-rs" not in default and "image" not in default, default.keys()
    assert "reqwest" not in default and "aster_forge_http" not in default, default.keys()
    assert not {"rustls", "native-tls", "aws-lc-rs", "ring"} & default.keys(), default.keys()

    image = base / "captcha-image"
    image.mkdir()
    (image / "src").mkdir()
    (image / "src/main.rs").write_text("fn main() {}\n")
    (image / "Cargo.toml").write_text(f"""[workspace]
[package]
name = "captcha-image-consumer"
version = "0.0.0"
edition = "2024"
[dependencies]
aster_forge_captcha = {{ path = {json.dumps(str(ROOT / "crates/aster_forge_captcha"))}, default-features = false, features = ["image"] }}
""")
    cargo(image, ["check"])
    image_deps = resolved(image, [])
    assert "captcha-rs" in image_deps, image_deps.keys()
    assert "reqwest" not in image_deps, image_deps.keys()
    assert not {"rustls", "native-tls", "aws-lc-rs", "ring"} & image_deps.keys(), image_deps.keys()

    turnstile = base / "captcha-turnstile"
    turnstile.mkdir()
    (turnstile / "src").mkdir()
    (turnstile / "src/main.rs").write_text("fn main() {}\n")
    (turnstile / "Cargo.toml").write_text(f"""[workspace]
[package]
name = "captcha-turnstile-consumer"
version = "0.0.0"
edition = "2024"
[dependencies]
aster_forge_captcha = {{ path = {json.dumps(str(ROOT / "crates/aster_forge_captcha"))}, default-features = false, features = ["turnstile"] }}
""")
    cargo(turnstile, ["check"])
    turnstile_deps = resolved(turnstile, [])
    assert "captcha-rs" not in turnstile_deps, turnstile_deps.keys()
    # An intermediate crate never chooses TLS: the default build has none (#166).
    assert not {"__tls", "__rustls", "native-tls"} & turnstile_deps.get("reqwest", set()), turnstile_deps["reqwest"]
    assert not {"rustls", "native-tls", "aws-lc-rs", "ring"} & turnstile_deps.keys(), turnstile_deps.keys()
    assert (
        not {"form", "query", "multipart", "stream", "charset", "http2", "system-proxy"}
        & turnstile_deps.get("reqwest", set())
    ), turnstile_deps["reqwest"]


def metrics_consumer(base):
    """Metrics, DB, middleware and observability choose no HTTP TLS; the product's choice is the only one."""
    metrics = base / "metrics-consumer"
    metrics.mkdir()
    (metrics / "src").mkdir()
    (metrics / "src/main.rs").write_text("fn main() {}\n")
    manifest = '[workspace]\n[package]\nname = "metrics-feature-consumer"\nversion = "0.0.0"\nedition = "2024"\n[features]\nrustls = ["aster_forge_http/rustls-aws-lc-rs"]\n[dependencies]\n'
    for name, extra in [
        ("http", ", default-features = false"),
        ("metrics", ', default-features = false, features = ["otlp"]'),
        ("db", ", default-features = false"),
        ("middleware", ', default-features = false, features = ["metrics"]'),
        ("observability", ', default-features = false, features = ["prometheus"]'),
    ]:
        crate = f"aster_forge_{name}"
        manifest += f"{crate} = {{ path = {json.dumps(str(ROOT / 'crates' / crate))}{extra} }}\n"
    (metrics / "Cargo.toml").write_text(manifest)
    for features in [[], ["rustls"]]:
        cargo(metrics, ["check"], features)
        deps = resolved(metrics, features)
        assert "native-tls" not in deps["reqwest"], deps["reqwest"]
        # metrics itself chooses nothing: TLS comes only from the product's own choice.
        assert ("__rustls" in deps["reqwest"]) == (features == ["rustls"]), deps["reqwest"]
    print("PASS combined DB/middleware/observability: no HTTP TLS unless the product chooses it", flush=True)


def database_consumer(base):
    """A domain store (config's `store`, with config's default `redis-rustls` and no Redis) keeps the
    consumer's native-tls or rustls DB backend and adds no other TLS stack; the default build (sqlx's
    rustls with aws-lc-rs, RFC 0003) has no ring."""
    database = base / "database-system-config"
    database.mkdir()
    (database / "src").mkdir()
    (database / "Cargo.toml").write_text(f"""[workspace]
[package]
name = "database-system-config-consumer"
version = "0.0.0"
edition = "2024"
[features]
native = ["aster_forge_db/native-tls"]
rustls = ["aster_forge_db/rustls-aws-lc-rs"]
[dependencies]
# The DB TLS features reach sqlx only with a network backend (#293).
aster_forge_db = {{ path = {json.dumps(str(ROOT / "crates/aster_forge_db"))}, default-features = false, features = ["postgres", "mysql"] }}
aster_forge_config = {{ path = {json.dumps(str(ROOT / "crates/aster_forge_config"))}, features = ["store"] }}
""")
    (database / "src/main.rs").write_text("""fn main() {
    let _ = std::any::type_name::<aster_forge_config::system::SystemConfigStore>();
}
""")
    for features, expected, forbidden in [
        (["native"], "native-tls", {"rustls", "aws-lc-rs", "ring"}),
        (["rustls"], "rustls", {"native-tls", "ring"}),
    ]:
        cargo(database, ["check"], features)
        deps = resolved(database, features)
        assert expected in deps and not forbidden & deps.keys(), (features, deps.keys())
    print("PASS the system config store preserves independent native/rustls DB backends", flush=True)
    default_has_no_ring(base, "db")


def redis_consumer(base):
    """The Redis default build (redis-rs's rustls with aws-lc-rs, RFC 0003) has no ring."""
    default_has_no_ring(base, "redis")


# Each crate test plan (RFC 0002) that names this script runs its own section.
SECTIONS = {
    "aster_forge_http": http_consumers,
    "aster_forge_crypto": crypto_consumers,
    "aster_forge_external_auth": external_auth_consumer,
    "aster_forge_captcha": captcha_consumer,
    "aster_forge_metrics": metrics_consumer,
    "aster_forge_mail": mail_consumers,
    "aster_forge_db": database_consumer,
    "aster_forge_redis": redis_consumer,
    "aster_forge_tls": mixed_provider_consumer,
}


def main():
    """Run the named packages' sections, or all of them."""
    selected = sys.argv[1:] or list(SECTIONS)
    with tempfile.TemporaryDirectory(prefix="forge-feature-consumers-") as directory:
        for package in selected:
            # Each section in its own directory: several share helpers that name their consumers.
            section = Path(directory) / package
            section.mkdir()
            SECTIONS[package](section)
    print("PASS isolated dependency trees, downstream external auth and disabled APIs", flush=True)


if __name__ == "__main__":
    main()
