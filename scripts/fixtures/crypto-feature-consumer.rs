fn main() -> Result<(), Box<dyn std::error::Error>> {
    use aster_forge_crypto::bytes_to_hex;
    assert_eq!(bytes_to_hex(&[0, 255]), "00ff");
    #[cfg(feature = "sha256")]
    assert_eq!(
        aster_forge_crypto::sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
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
    #[cfg(feature = "hmac-sha256")]
    assert_eq!(
        aster_forge_crypto::hmac_sha256_hex(&[0x0b; 20], b"Hi There")?,
        "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
    );
    #[cfg(feature = "hmac-sha384")]
    {
        use aster_forge_crypto::{hmac_sha384, verify_hmac_sha384};
        let tag = hmac_sha384(b"key", b"fixture")?;
        assert!(verify_hmac_sha384(b"key", b"fixture", &tag)?);
    }
    #[cfg(feature = "hmac-sha512")]
    {
        use aster_forge_crypto::{hmac_sha512, verify_hmac_sha512};
        let tag = hmac_sha512(b"key", b"fixture")?;
        assert!(verify_hmac_sha512(b"key", b"fixture", &tag)?);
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
