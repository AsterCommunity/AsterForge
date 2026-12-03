"""Unit tests for check-native-tls.py's tree scan."""

import importlib.util
import unittest
from pathlib import Path

SPEC = importlib.util.spec_from_file_location("check_native_tls", Path(__file__).resolve().parent.parent / "check-native-tls.py")
MODULE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MODULE)


class NativeCrates(unittest.TestCase):
    def test_a_rustls_only_tree_has_none(self):
        tree = "aster_forge_db v0.1.0 (/w/crates/aster_forge_db)\nrustls v0.23.31\nsqlx-core v0.9.1\ntokio-rustls v0.26.2\n"
        self.assertEqual(MODULE.native_crates(tree), [])

    def test_native_tls_and_openssl_are_found_once(self):
        tree = "aster_forge_x v0.1.0 (/w)\nnative-tls v0.2.14\nopenssl v0.10.73\nnative-tls v0.2.14\nopenssl-sys v0.9.109\n"
        self.assertEqual(MODULE.native_crates(tree), ["native-tls", "openssl", "openssl-sys"])

    def test_platform_verifier_crates_are_not_native_tls(self):
        tree = "rustls-platform-verifier v0.6.1\nsecurity-framework v3.2.0\nschannel v0.1.27\n"
        self.assertEqual(MODULE.native_crates(tree), [])

    def test_names_must_match_exactly(self):
        self.assertEqual(MODULE.native_crates("native-tls-shim v1.0.0\nmy-openssl v1.0.0\n\n"), [])


class RustlsCrates(unittest.TestCase):
    def test_a_native_only_tree_has_none(self):
        self.assertEqual(MODULE.rustls_crates("redis v1.8.3\nnative-tls v0.2.14\ntokio-native-tls v0.3.1\n"), [])

    def test_a_native_feature_that_also_selected_rustls_is_found(self):
        tree = "redis v1.8.3\nnative-tls v0.2.14\nrustls v0.23.31\ntokio-rustls v0.26.2\n"
        self.assertEqual(MODULE.rustls_crates(tree), ["rustls", "tokio-rustls"])


if __name__ == "__main__":
    unittest.main()
