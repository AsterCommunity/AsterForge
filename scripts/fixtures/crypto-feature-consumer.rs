fn main() -> Result<(), Box<dyn std::error::Error>> {
    use aster_forge_crypto::bytes_to_hex;
    assert_eq!(bytes_to_hex(&[0, 255]), "00ff");
    assert!(aster_forge_crypto::constant_time_eq(b"token", b"token"));
    assert!(!aster_forge_crypto::constant_time_eq(b"token", b"tokeN"));
    #[cfg(feature = "sha256")]
    {
        assert_eq!(
            aster_forge_crypto::sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let stored: String = aster_forge_crypto::TokenHash::of("abc").into();
        assert!(aster_forge_crypto::TokenHash::of("abc") == stored.as_str());
        let mut hasher = aster_forge_crypto::Sha256Hasher::new();
        hasher.update(b"a").update(b"bc");
        assert_eq!(hasher.finalize_hex(), aster_forge_crypto::sha256_hex(b"abc"));
        let mut framed = aster_forge_crypto::Sha256Hasher::new();
        framed.update_framed(b"ab").update_framed(b"c");
        let mut moved = aster_forge_crypto::Sha256Hasher::new();
        moved.update_framed(b"a").update_framed(b"bc");
        assert_ne!(framed.finalize(), moved.finalize());
    }
    #[cfg(feature = "password")]
    {
        use aster_forge_crypto::{
            PasswordHashPolicy, PasswordHashVerificationLimits, PasswordHashWorkFactor,
        };
        let policy = PasswordHashPolicy::new(
            PasswordHashWorkFactor::new(8, 1, 1, 32)?,
            PasswordHashVerificationLimits::new(8, 1, 1, 32)?,
        )?;
        let hash = aster_forge_crypto::hash_password("test", &policy)?;
        assert!(aster_forge_crypto::verify_password("test", &hash, &policy)?.is_valid());
    }
    #[cfg(feature = "sha384")]
    {
        let mut hasher = aster_forge_crypto::Sha384Hasher::new();
        hasher.update(b"a").update(b"bc");
        assert_eq!(
            bytes_to_hex(&hasher.finalize()),
            "cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed8086072ba1e7cc2358baeca134c825a7"
        );
    }
    #[cfg(feature = "random")]
    {
        let mut bytes = [0_u8; 32];
        aster_forge_crypto::fill_random(&mut bytes)?;
        assert_ne!(bytes, [0_u8; 32]);
    }
    #[cfg(feature = "signature")]
    {
        assert_eq!(
            aster_forge_crypto::SignatureAlgorithm::from_jose_name("RS256")?,
            aster_forge_crypto::SignatureAlgorithm::Rs256
        );
        assert!(aster_forge_crypto::SignatureAlgorithm::from_jose_name("none").is_err());
    }
    #[cfg(feature = "hmac")]
    {
        use aster_forge_crypto::{
            CryptoError, HmacAlgorithm, HmacSha256Key, bytes_to_hex, hmac_sign, hmac_verify,
        };
        assert_eq!(
            bytes_to_hex(hmac_sign(HmacAlgorithm::Sha256, &[0x0b; 20], b"Hi There")?.as_bytes()),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        let key = HmacSha256Key::new(&[0x42; 32]).ok_or("a 32-byte key")?;
        assert_eq!(
            key.mac_hex(&[b"code\n", b"com.example.email-code", b"\n", b"123456"]),
            "dfab4c9091f14b8da6aada5fca7beaa6a2f60655cc141739eaa51fc6a7f3ac74"
        );
        assert!(HmacSha256Key::new(&[0x42; 31]).is_none());
        for algorithm in [
            HmacAlgorithm::Sha1,
            HmacAlgorithm::Sha256,
            HmacAlgorithm::Sha384,
            HmacAlgorithm::Sha512,
        ] {
            let tag = hmac_sign(algorithm, b"key", b"fixture")?;
            hmac_verify(algorithm, b"key", b"fixture", tag.as_bytes())?;
            assert!(matches!(
                hmac_verify(algorithm, b"key", b"other", tag.as_bytes()),
                Err(CryptoError::MacMismatch)
            ));
        }
    }
    #[cfg(feature = "master-key")]
    {
        let key = aster_forge_crypto::MasterKey::generate();
        assert_eq!(
            *key.derive_subkey("fixture:v1"),
            *key.derive_subkey("fixture:v1")
        );
        assert!(aster_forge_crypto::MasterKey::new("short").is_err());
    }
    #[cfg(all(feature = "hmac", feature = "master-key"))]
    {
        let key = aster_forge_crypto::MasterKey::generate();
        let derived = aster_forge_crypto::HmacSha256Key::derive(&key, "fixture:v1");
        assert_eq!(
            derived.mac_hex(&[b"x"]),
            aster_forge_crypto::HmacSha256Key::derive(&key, "fixture:v1").mac_hex(&[b"x"])
        );
    }
    #[cfg(feature = "secret-envelope-format")]
    {
        use aster_forge_crypto::{CryptoError, SecretEnvelope};
        let text = "v1:AAECAwQFBgcICQoL:c2VhbGVkLCAxNiBieXRlcw";
        let envelope: SecretEnvelope = text.parse()?;
        assert_eq!(envelope.as_str(), text);
        assert_eq!(SecretEnvelope::parse(text)?.to_string(), text);
        assert!(matches!(
            SecretEnvelope::parse("plain"),
            Err(CryptoError::InvalidSecretEnvelope)
        ));
    }
    #[cfg(feature = "secret-envelope")]
    {
        use aster_forge_crypto::{MasterKey, SecretContext, SecretSealer};
        const CONTEXT: SecretContext = SecretContext::new("fixture:v1");
        let sealer = SecretSealer::new(CONTEXT, MasterKey::generate());
        let envelope = sealer.seal(b"aad", b"test")?;
        assert_eq!(sealer.open(b"aad", &envelope)?.plaintext(), b"test");
    }
    #[cfg(feature = "secret-envelope")]
    {
        let envelope = aster_forge_crypto::encrypt_secret(
            b"fixture master key",
            b"fixture:v1",
            b"aad",
            b"test",
        )?;
        assert_eq!(
            aster_forge_crypto::decrypt_secret(
                b"fixture master key",
                b"fixture:v1",
                b"aad",
                &envelope
            )?,
            b"test"
        );
    }
    Ok(())
}
