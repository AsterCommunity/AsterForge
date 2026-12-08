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
        let hash = aster_forge_crypto::hash_password_with_policy("test", &policy)?;
        assert!(aster_forge_crypto::verify_password_with_policy("test", &hash, &policy)?.is_valid);
    }
    #[cfg(feature = "hmac")]
    {
        use aster_forge_crypto::{CryptoError, HmacAlgorithm, hmac_sign, hmac_verify};
        assert_eq!(
            aster_forge_crypto::hmac_sha256_hex(&[0x0b; 20], b"Hi There")?,
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        for algorithm in [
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
