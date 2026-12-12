//! `SecretSealer` reads every envelope products already store.
//!
//! The fixtures below are frozen outputs of the pre-`SecretSealer`
//! `aster_forge_crypto::encrypt_secret` (origin/master `068f9ee1`, random
//! nonces), made with the contexts, AAD shapes and key shapes Drive and
//! Yggdrasil use today. Never regenerate them: their point is that bytes
//! written by an older release stay readable. A failure here means every
//! encrypted secret of that product becomes unreadable after the upgrade.
#![cfg(feature = "secret-envelope")]

use aster_forge_crypto::{
    CryptoError, MasterKey, MasterKeyProblem, SealedWith, SecretContext, SecretSealer,
    decrypt_secret,
};

/// Both products' `random_hex_secret` shape: 32 random bytes as lowercase hex.
const HEX_KEY: &str = "3f8a1c9e5b7d2046e1a9c3b5d7f80214365879abcdef0123456789abcdef0a1b";
/// The key of the fixed-nonce fixtures in Drive's and Forge's own tests.
const TEST_KEY: &str = "forge-secret-envelope-test-master-key";
/// A storage key configured with surrounding spaces. Drive's storage wrapper
/// trims before use; its MFA wrapper does not.
const PADDED_KEY: &str = "  storage-credential-key-with-padding-0123  ";

/// Drive's MFA wrapper, `src/services/auth/mfa/crypto.rs`.
const DRIVE_MFA: SecretContext = SecretContext::new("asterdrive:mfa-secret:v1");
/// Drive's storage wrapper, `src/services/storage_policy/credential/crypto.rs`.
const DRIVE_STORAGE: SecretContext = SecretContext::new("asterdrive:storage-credential-token:v1");
/// Yggdrasil issue 102: the signature private key in `system_config`.
const YGG_SIGNATURE: SecretContext = SecretContext::new("asteryggdrasil:signature-private-key:v1");

const CONTEXTS: [SecretContext; 3] = [DRIVE_MFA, DRIVE_STORAGE, YGG_SIGNATURE];

const YGG_PEM: &str = "-----BEGIN PRIVATE KEY-----\nMIIJQgIBADANBgkqhkiG9w0BAQEFAASCCSwwggkoAgEAAoICAQDfixtureonly\n-----END PRIVATE KEY-----\n";

struct Fixture {
    name: &'static str,
    /// The key bytes `encrypt_secret` received.
    key: &'static str,
    context: SecretContext,
    aad: &'static str,
    plaintext: &'static [u8],
    envelope: &'static str,
}

const FIXTURES: &[Fixture] = &[
    Fixture {
        name: "Drive MFA factor secret (mfa_factor:{user}:{method})",
        key: HEX_KEY,
        context: DRIVE_MFA,
        aad: "mfa_factor:7:totp",
        plaintext: b"JBSWY3DPEHPK3PXP",
        envelope: "v1:AuY9wRoc_355wmjE:QDYgQTJ2T2vyY4f4N0fxPDUTscsJ3BJuIPe7N-kqUgM",
    },
    Fixture {
        name: "Drive MFA setup flow (mfa_totp_setup:{user})",
        key: HEX_KEY,
        context: DRIVE_MFA,
        aad: "mfa_totp_setup:7",
        plaintext: b"KRSXG5CTMVRXEZLU",
        envelope: "v1:7HsJtL-MgW37ZmZJ:nXhkvPECRKkiX5fLq5keyYGc6Rrcyn5DB2Ij-VOuM1c",
    },
    Fixture {
        name: "Drive MFA with the test key",
        key: TEST_KEY,
        context: DRIVE_MFA,
        aad: "mfa_factor:7:totp",
        plaintext: b"JBSWY3DPEHPK3PXP",
        envelope: "v1:A4W2o6SeJGeiatAq:QOF4Q6EugpN6ceHQxMxfEWOswatCV1asLsqCMdKtCm4",
    },
    Fixture {
        name: "Drive MFA fixed-nonce fixture (Drive and Forge tests)",
        key: TEST_KEY,
        context: DRIVE_MFA,
        aad: "mfa_factor:7:totp",
        plaintext: b"JBSWY3DPEHPK3PXP",
        envelope: "v1:AAECAwQFBgcICQoL:pt1VIrNAcBeWaV0OT5oopWy1VJSEeAF3WeFu3yRJ_EE",
    },
    Fixture {
        name: "Drive storage token (storage_policy_credential:{policy}:{provider}:{token})",
        key: HEX_KEY,
        context: DRIVE_STORAGE,
        aad: "storage_policy_credential:9:microsoft_graph:access",
        plaintext: b"opaque-access-token",
        envelope: "v1:_VmGIO0I6rUDpJK6:Stn_aL1_2CZFwuGElyyV6JRZeo5SJYUZ-qv6CQoekCfed7Q",
    },
    Fixture {
        name: "Drive storage fixed-nonce fixture (Drive and Forge tests)",
        key: TEST_KEY,
        context: DRIVE_STORAGE,
        aad: "storage_policy_credential:9:microsoft_graph:access",
        plaintext: b"opaque-access-token",
        envelope: "v1:AAECAwQFBgcICQoL:lVf2A9KFG97Bm8ru8l9wF-i_taTNtAbZ-MYT3Kujr95sOUE",
    },
    Fixture {
        name: "Drive connector credential, inner envelope of the JSON wrapper \
               (storage_policy_connector_credential:{policy}:{connector}:{schema})",
        key: HEX_KEY,
        context: DRIVE_STORAGE,
        aad: "storage_policy_connector_credential:7:asterdrive.storage.s3:1",
        plaintext: br#"{"access_key_id":"AKIAFIXTURE","secret_access_key":"fixture"}"#,
        envelope: "v1:h12i1hjCgOZtCU1c:UlvrnE-1l7ZqXQxLmcKHg90GnGUkdST-8l4TGhX1Jk6E2TbVqp_4tuOXsMGa3Gl4EVXMFvz6v1Ra4q48D5oiXUP2HxhCjxUqLbS7ZHE",
    },
    Fixture {
        name: "Drive storage token sealed with a trimmed padded key",
        key: "storage-credential-key-with-padding-0123",
        context: DRIVE_STORAGE,
        aad: "storage_policy_credential:9:microsoft_graph:refresh",
        plaintext: b"opaque-refresh-token",
        envelope: "v1:ZePfMC002g0MwpAD:uM__7WeXKxPaNJa6uqVaKgsOc_0xbizEnqlbkLbJs478X1TP",
    },
    Fixture {
        name: "Ygg signature private key (system_config:yggdrasil_signature_private_key)",
        key: HEX_KEY,
        context: YGG_SIGNATURE,
        aad: "system_config:yggdrasil_signature_private_key",
        plaintext: YGG_PEM.as_bytes(),
        envelope: "v1:GFBA5WGQD82rMZpo:-fmKvwc389h7AuoxELdSAQDXOemiIKff0XMKKCxeMPXmj4IvFFShsZ7F-4r0ThnOZTV9peuAAEOuWfhCOmJBlekpTKPopyaZs84sC3zG3zNCfuE-oADrYx3krcNX43xkj6B6Lqv9DTLUwtsiXEeMOXPgXjcYBaOt9c8UUYkBcM0c09i-hw",
    },
];

/// Drive MFA sealed with the untrimmed padded key (the MFA wrapper uses the
/// configured bytes as they are).
const DRIVE_MFA_PADDED_ENVELOPE: &str =
    "v1:dq1JYlUnwqtIc9wh:cBwgwSDrOVbOhX3HLTPyTEeyl5esSIXJSmTx-8l49Fg";

fn master(value: &str) -> MasterKey {
    MasterKey::new(value).expect("fixture keys are valid master keys")
}

#[test]
fn every_legacy_envelope_opens_with_its_key_and_context() {
    for fixture in FIXTURES {
        let sealer = SecretSealer::new(fixture.context, master(fixture.key));
        let opened = sealer
            .open(fixture.aad.as_bytes(), fixture.envelope)
            .unwrap_or_else(|error| panic!("{}: {error}", fixture.name));
        assert_eq!(opened.plaintext(), fixture.plaintext, "{}", fixture.name);
        assert_eq!(
            opened.sealed_with(),
            SealedWith::Current,
            "{}: opened by the current key",
            fixture.name
        );
    }
}

#[test]
fn legacy_envelopes_open_through_the_previous_key_and_ask_for_a_reseal() {
    for fixture in FIXTURES {
        let rotated = SecretSealer::new(fixture.context, MasterKey::generate())
            .with_previous(master(fixture.key));
        let opened = rotated
            .open(fixture.aad.as_bytes(), fixture.envelope)
            .unwrap_or_else(|error| panic!("{}: {error}", fixture.name));
        assert_eq!(opened.plaintext(), fixture.plaintext, "{}", fixture.name);
        assert_eq!(
            opened.sealed_with(),
            SealedWith::Previous,
            "{}",
            fixture.name
        );

        let resealed = rotated
            .seal(fixture.aad.as_bytes(), opened.plaintext())
            .unwrap();
        let reopened = rotated.open(fixture.aad.as_bytes(), &resealed).unwrap();
        assert_eq!(reopened.plaintext(), fixture.plaintext, "{}", fixture.name);
        assert_eq!(
            reopened.sealed_with(),
            SealedWith::Current,
            "{}",
            fixture.name
        );
    }
}

#[test]
fn legacy_envelopes_never_open_under_another_context() {
    for fixture in FIXTURES {
        for other in CONTEXTS
            .into_iter()
            .filter(|other| *other != fixture.context)
        {
            // Neither as the current key nor through the previous-key fallback.
            for sealer in [
                SecretSealer::new(other, master(fixture.key)),
                SecretSealer::new(other, MasterKey::generate()).with_previous(master(fixture.key)),
            ] {
                assert!(
                    matches!(
                        sealer.open(fixture.aad.as_bytes(), fixture.envelope),
                        Err(CryptoError::SecretEnvelopeAuthentication)
                    ),
                    "{} opened under {}",
                    fixture.name,
                    other.as_str()
                );
            }
        }
    }
}

#[test]
fn legacy_envelopes_never_open_with_another_aad_or_key() {
    for fixture in FIXTURES {
        let sealer = SecretSealer::new(fixture.context, master(fixture.key));
        assert!(
            matches!(
                sealer.open(b"mfa_factor:8:totp", fixture.envelope),
                Err(CryptoError::SecretEnvelopeAuthentication)
            ),
            "{}",
            fixture.name
        );
        assert!(
            matches!(
                SecretSealer::new(fixture.context, MasterKey::generate())
                    .open(fixture.aad.as_bytes(), fixture.envelope),
                Err(CryptoError::SecretEnvelopeAuthentication)
            ),
            "{}",
            fixture.name
        );
    }
}

/// A v1 reader written from the published format alone, with no code from
/// this crate: `v1:<base64url nonce>:<base64url ciphertext and tag>`, no
/// padding; the key is HKDF-SHA256 (no salt, IKM the master-key bytes, info
/// the context) expanded to 32 bytes; AES-256-GCM with the 12-byte nonce and
/// the AAD. Any release that reads v1 reads what this reads, so it stands in
/// for the previous release's reader without depending on it.
fn published_v1_reader(key: &[u8], context: &[u8], aad: &[u8], envelope: &str) -> Option<Vec<u8>> {
    use aes_gcm::aead::{Aead, KeyInit, Payload};
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;

    let mut parts = envelope.split(':');
    let (Some("v1"), Some(nonce), Some(ciphertext), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    let nonce: [u8; 12] = URL_SAFE_NO_PAD.decode(nonce).ok()?.try_into().ok()?;
    let ciphertext = URL_SAFE_NO_PAD.decode(ciphertext).ok()?;
    let mut derived = [0_u8; 32];
    hkdf::Hkdf::<sha2::Sha256>::new(None, key)
        .expand(context, &mut derived)
        .ok()?;
    aes_gcm::Aes256Gcm::new_from_slice(&derived)
        .ok()?
        .decrypt(
            &nonce.into(),
            Payload {
                msg: &ciphertext,
                aad,
            },
        )
        .ok()
}

/// A rolling deployment may still run the previous release while this one
/// seals. What the sealer writes must read with the published v1 format
/// (independently of this crate's reader) and with `decrypt_secret`; the
/// frozen fixtures must read with the independent reader too, which pins the
/// reader itself to the format.
#[test]
fn sealed_envelopes_stay_readable_by_an_independent_v1_reader() {
    for fixture in FIXTURES {
        let context = fixture.context.as_str().as_bytes();
        let aad = fixture.aad.as_bytes();
        assert_eq!(
            published_v1_reader(fixture.key.as_bytes(), context, aad, fixture.envelope).as_deref(),
            Some(fixture.plaintext),
            "frozen: {}",
            fixture.name
        );
        let envelope = SecretSealer::new(fixture.context, master(fixture.key))
            .seal(aad, fixture.plaintext)
            .unwrap();
        assert_eq!(
            published_v1_reader(fixture.key.as_bytes(), context, aad, &envelope).as_deref(),
            Some(fixture.plaintext),
            "sealed: {}",
            fixture.name
        );
        assert_eq!(
            decrypt_secret(fixture.key.as_bytes(), context, aad, &envelope).unwrap(),
            fixture.plaintext,
            "{}",
            fixture.name
        );
        // The independent reader rejects what it must, so its acceptance
        // above means something.
        assert_eq!(
            published_v1_reader(fixture.key.as_bytes(), context, b"other aad", &envelope),
            None
        );
    }
}

/// Drive's storage wrapper trimmed the configured key, so removing the
/// padding from the configuration (which `MasterKey` now demands) keeps its
/// envelopes readable.
#[test]
fn a_trimmed_storage_key_still_opens_after_the_padding_is_removed() {
    assert_eq!(
        MasterKey::new(PADDED_KEY).unwrap_err(),
        MasterKeyProblem::SurroundingWhitespace
    );
    let opened = SecretSealer::new(DRIVE_STORAGE, master(PADDED_KEY.trim()))
        .open(
            b"storage_policy_credential:9:microsoft_graph:refresh",
            "v1:ZePfMC002g0MwpAD:uM__7WeXKxPaNJa6uqVaKgsOc_0xbizEnqlbkLbJs478X1TP",
        )
        .unwrap();
    assert_eq!(opened.plaintext(), b"opaque-refresh-token");
}

/// Envelopes sealed with a key `MasterKey` refuses (here Drive's MFA wrapper,
/// which used a padded key untrimmed) cannot be opened by any `SecretSealer`:
/// the padded key is refused and the trimmed key is a different key. They are
/// still recoverable: the migration path is `decrypt_secret` with the old key
/// bytes, then sealing again under a valid key. Strict validation of the key
/// in use is unchanged; see the CHANGELOG upgrade notes.
#[test]
fn an_envelope_of_a_refused_key_migrates_through_decrypt_secret() {
    assert_eq!(
        MasterKey::new(PADDED_KEY).unwrap_err(),
        MasterKeyProblem::SurroundingWhitespace
    );
    assert!(matches!(
        SecretSealer::new(DRIVE_MFA, master(PADDED_KEY.trim()))
            .open(b"mfa_factor:7:totp", DRIVE_MFA_PADDED_ENVELOPE),
        Err(CryptoError::SecretEnvelopeAuthentication)
    ));

    // Migration: read with the old key bytes, seal under a valid key.
    let plaintext = decrypt_secret(
        PADDED_KEY.as_bytes(),
        DRIVE_MFA.as_str().as_bytes(),
        b"mfa_factor:7:totp",
        DRIVE_MFA_PADDED_ENVELOPE,
    )
    .unwrap();
    assert_eq!(plaintext, b"JBSWY3DPEHPK3PXP");
    let sealer = SecretSealer::new(DRIVE_MFA, MasterKey::generate());
    let migrated = sealer.seal(b"mfa_factor:7:totp", &plaintext).unwrap();
    let opened = sealer.open(b"mfa_factor:7:totp", &migrated).unwrap();
    assert_eq!(opened.plaintext(), b"JBSWY3DPEHPK3PXP");
    assert_eq!(opened.sealed_with(), SealedWith::Current);
}
