#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use super::{
    SignatureAlgorithm, SignatureError, SignaturePublicKey, SignatureTestKey, SignatureVerifier,
};
use base64::Engine as _;

const MESSAGE: &[u8] = b"aster-forge-signature-contract";

fn verifier(key: &SignatureTestKey) -> SignatureVerifier {
    SignatureVerifier::new(key.algorithm(), key.public_key().clone()).unwrap()
}

#[test]
fn every_allow_listed_algorithm_verifies_and_rejects_tampering() {
    for algorithm in [
        SignatureAlgorithm::Rs256,
        SignatureAlgorithm::Ps256,
        SignatureAlgorithm::Es256,
        SignatureAlgorithm::Es384,
        SignatureAlgorithm::EdDsa,
    ] {
        let key = SignatureTestKey::generate(algorithm).unwrap();
        let signature = key.sign(MESSAGE).unwrap();
        let verifier = verifier(&key);
        verifier.verify(MESSAGE, &signature).unwrap();
        assert_eq!(
            verifier.verify(b"changed message", &signature),
            Err(SignatureError::InvalidSignature)
        );
        let mut changed = signature;
        changed[0] ^= 1;
        assert_eq!(
            verifier.verify(MESSAGE, &changed),
            Err(SignatureError::InvalidSignature)
        );
        assert_eq!(
            verifier.verify(MESSAGE, &[0_u8; 1]),
            Err(SignatureError::InvalidSignatureEncoding)
        );
    }
}

#[test]
fn algorithm_names_are_exact_and_never_include_none_or_hmac() {
    for (name, algorithm) in [
        ("RS256", SignatureAlgorithm::Rs256),
        ("PS256", SignatureAlgorithm::Ps256),
        ("ES256", SignatureAlgorithm::Es256),
        ("ES384", SignatureAlgorithm::Es384),
        ("EdDSA", SignatureAlgorithm::EdDsa),
    ] {
        assert_eq!(SignatureAlgorithm::from_jose_name(name), Ok(algorithm));
        assert_eq!(algorithm.jose_name(), name);
    }
    for refused in ["none", "None", "HS256", "RS512", "rs256", "", "Ed25519"] {
        assert_eq!(
            SignatureAlgorithm::from_jose_name(refused),
            Err(SignatureError::UnsupportedAlgorithm),
            "{refused}"
        );
    }
}

#[test]
fn a_key_family_cannot_be_used_with_another_algorithms() {
    let rsa = SignatureTestKey::generate(SignatureAlgorithm::Rs256).unwrap();
    let ec = SignatureTestKey::generate(SignatureAlgorithm::Es256).unwrap();
    let ed = SignatureTestKey::generate(SignatureAlgorithm::EdDsa).unwrap();
    for (algorithm, key) in [
        (SignatureAlgorithm::Es256, rsa.public_key()),
        (SignatureAlgorithm::Rs256, ec.public_key()),
        (SignatureAlgorithm::EdDsa, ec.public_key()),
        (SignatureAlgorithm::Es384, ec.public_key()),
    ] {
        assert_eq!(
            SignatureVerifier::new(algorithm, key.clone()).unwrap_err(),
            SignatureError::AlgorithmKeyMismatch
        );
    }
    assert_eq!(
        SignatureVerifier::new(SignatureAlgorithm::Es256, ed.public_key().clone()).unwrap_err(),
        SignatureError::AlgorithmKeyMismatch
    );
}

#[test]
fn malformed_public_keys_fail_at_construction() {
    for (algorithm, key) in [
        (
            SignatureAlgorithm::Rs256,
            SignaturePublicKey::Rsa {
                modulus: vec![1; 255],
                exponent: vec![1, 0, 1],
            },
        ),
        (
            SignatureAlgorithm::Es256,
            SignaturePublicKey::P256 {
                x: vec![0; 32],
                y: vec![0; 32],
            },
        ),
        (
            SignatureAlgorithm::Es384,
            SignaturePublicKey::P384 {
                x: vec![0; 47],
                y: vec![0; 48],
            },
        ),
        (
            SignatureAlgorithm::EdDsa,
            SignaturePublicKey::Ed25519(vec![0; 31]),
        ),
    ] {
        assert_eq!(
            SignatureVerifier::new(algorithm, key).unwrap_err(),
            SignatureError::InvalidPublicKey
        );
    }
}

struct FixedJws {
    algorithm: SignatureAlgorithm,
    key: SignaturePublicKey,
    compact: &'static str,
}

fn decode_base64url(value: &str) -> Vec<u8> {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(value)
        .unwrap()
}

fn rsa_key(modulus: &str, exponent: &str) -> SignaturePublicKey {
    SignaturePublicKey::Rsa {
        modulus: decode_base64url(modulus),
        exponent: decode_base64url(exponent),
    }
}

fn p256_key(x: &str, y: &str) -> SignaturePublicKey {
    SignaturePublicKey::P256 {
        x: decode_base64url(x),
        y: decode_base64url(y),
    }
}

fn p384_key(x: &str, y: &str) -> SignaturePublicKey {
    SignaturePublicKey::P384 {
        x: decode_base64url(x),
        y: decode_base64url(y),
    }
}

fn fixed_jws_vectors() -> [FixedJws; 5] {
    [
        // RFC 7515 Appendix A.2: RS256 over a fixed RFC 7515 key and signing input.
        FixedJws {
            algorithm: SignatureAlgorithm::Rs256,
            key: rsa_key(
                "ofgWCuLjybRlzo0tZWJjNiuSfb4p4fAkd_wWJcyQoTbji9k0l8W26mPddx\
                 HmfHQp-Vaw-4qPCJrcS2mJPMEzP1Pt0Bm4d4QlL-yRT-SFd2lZS-pCgNMs\
                 D1W_YpRPEwOWvG6b32690r2jZ47soMZo9wGzjb_7OMg0LOL-bSf63kpaSH\
                 SXndS5z5rexMdbBYUsLA9e-KXBdQOS-UTo7WTBEMa2R2CapHg665xsmtdV\
                 MTBQY4uDZlxvb3qCo5ZwKh9kG4LT6_I5IhlJH7aGhyxXFvUK-DWNmoudF8\
                 NAco9_h9iaGNj8q2ethFkMLs91kzk2PAcDTW9gb54h4FRWyuXpoQ",
                "AQAB",
            ),
            compact: "eyJhbGciOiJSUzI1NiJ9\
                      .eyJpc3MiOiJqb2UiLA0KICJleHAiOjEzMDA4MTkzODAsDQogImh0dHA6Ly9leGFtcGxlLmNvbS9pc19yb290Ijp0cnVlfQ\
                      .cC4hiUPoj9Eetdgtv3hF80EGrhuB__dzERat0XF9g2VtQgr9PJbu3XOiZj5RZmh7AAuHIm4Bh-0Qc_lF5YKt_O8W2Fp5jujGbds9uJdbF9CUAr7t1dnZcAcQjbKBYNX4BAynRFdiuB--f_nZLgrnbyTyWzO75vRK5h6xBArLIARNPvkSjtQBMHlb1L07Qe7K0GarZRmB_eSN9383LcOLn6_dO--xi12jzDwusC-eOkHWEsqtFZESc6BfI7noOPqvhJ1phCnvWh6IeYI2w9QOYEUipUTI8np6LbgGY9Fs98rqVt5AXLIhWkWywlVmtVrBp0igcN_IoypGlUPQGe77Rw",
        },
        // RFC 7515 Appendix A.3: ES256 over the RFC public P-256 key and signing input.
        FixedJws {
            algorithm: SignatureAlgorithm::Es256,
            key: p256_key(
                "f83OJ3D2xF1Bg8vub9tLe1gHMzV76e8Tus9uPHvRVEU",
                "x_FEzRu9m36HLN_tue659LNpXW6pCyStikYjKIWI5a0",
            ),
            compact: "eyJhbGciOiJFUzI1NiJ9\
                      .eyJpc3MiOiJqb2UiLA0KICJleHAiOjEzMDA4MTkzODAsDQogImh0dHA6Ly9leGFtcGxlLmNvbS9pc19yb290Ijp0cnVlfQ\
                      .DtEhU3ljbEg8L38VWAfUAqOyKAM6-Xx-F4GawxaepmXFCgfTjDxw5djxLa8ISlSApmWQxfKTUJqPP3-Kg6NU1Q",
        },
        // RFC 8037 Appendix A.4: Ed25519 EdDSA over the RFC public key and signing input.
        FixedJws {
            algorithm: SignatureAlgorithm::EdDsa,
            key: SignaturePublicKey::Ed25519(decode_base64url(
                "11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo",
            )),
            compact: "eyJhbGciOiJFZERTQSJ9\
                      .RXhhbXBsZSBvZiBFZDI1NTE5IHNpZ25pbmc\
                      .hgyY0il_MGCjP0JzlnLWG1PPOt7-09PGcvMg3AIbQR6dWbhijcNR4ki4iylGjg5BhVsPt9g7sVvpAr_MuM0KAg",
        },
        // Generated with Node.js/OpenSSL, not with this crate: PS256 with JWA salt length 32.
        FixedJws {
            algorithm: SignatureAlgorithm::Ps256,
            key: rsa_key(
                "kokKA3M2HASOLTN5oiEW5cWFgqQ5vUadTvSXkXhjXCYBSc1L_agAmDSO-N0wlzToP2eB5pAIfeRYGDFYh48O5tNb_r67O02exyFDKaDGfJ6Cm-o9HEsz_a7agbGsAB_KRESFDfyx27ia87NT5XVlcvWTroZ36QgD8lxB5UZYeSDX9GFmuk4MQyPmB5r_zkwGc9SUnSrRuD8Hprzb66fu7xPBKZ1SoXUHGgRKSNL9CZ9XD_GxSyhoemyYC-JbYBMJNO-fsolM83CrVAquf0jx7AWwC8juMIO7U-HS4JPT14SVXyjx86MheP-EqZyBPP5YOwqbWWuSXNU2Yv87ztHvhQ",
                "AQAB",
            ),
            compact: "eyJhbGciOiJQUzI1NiJ9\
                      .eyJpc3MiOiJqb2UiLCJleHAiOjEzMDA4MTkzODAsImh0dHA6Ly9leGFtcGxlLmNvbS9pc19yb290Ijp0cnVlfQ\
                      .aIZtR8msiFv_NiI3vLVXXviNf983R4XouwkoJW8ymiUevbY4i3q0vbb-OOpAEJkqRzKIkY0ujId9x2EXZgjtL4dTrPMKWs_1KEUKAmyWyPLeL2spXKBMhiQ6WCG8WGBFw755Pr1v8YV3RxQEWg3qbh1wng8xHRUdZK-yq63-vxvJqwm464EdcoEjXJuJuIl0tPYdybIdFivpUrrtWbyf8R6aSwJJcYxfxAHSQei_NUhqDkaIJf423Q4l4IPA8ntRojVt33OQ50jL3Nvf_UgiNt-1noowACYS1yAXipXbYyJYr4wM-lpMgSM-JgwjaEoGUzfEyE6-1HFPTOTXHk2P6w",
        },
        // Generated with Node.js/OpenSSL, not with this crate: ES384 over a P-384 public key.
        FixedJws {
            algorithm: SignatureAlgorithm::Es384,
            key: p384_key(
                "aJr92Zs04679iUJQyegbJuEjjZN9biVWmCuehcVc7euaAdfbGWvBx38HSEhMiVO5",
                "mR3cmsCJUbplM25TaVBUzC_PbwK7WHhAa-3-F9kWRU6eS6rP2lN2z7-J-mmN78lB",
            ),
            compact: "eyJhbGciOiJFUzM4NCJ9\
                      .eyJpc3MiOiJqb2UiLCJleHAiOjEzMDA4MTkzODAsImh0dHA6Ly9leGFtcGxlLmNvbS9pc19yb290Ijp0cnVlfQ\
                      .raRCpeH7pDTzkxspk8g25-jIltvgWJzv8_p_UmW5nUwR4n7GZvSmadxEmp3RZzCrxbmaX_E5sdzzqBdRHcLgH1Zc4dIbzdgOeuoWI_dtyoQiQCAg6eZpXg7f4fxMyjOo",
        },
    ]
}

#[test]
fn independent_fixed_vectors_verify_and_remain_tamper_sensitive() {
    for vector in fixed_jws_vectors() {
        let mut parts = vector.compact.split('.');
        let header = parts.next().unwrap();
        let payload = parts.next().unwrap();
        let signature = parts.next().unwrap();
        assert!(parts.next().is_none());

        let signing_input = format!("{header}.{payload}");
        let signature_bytes = decode_base64url(signature);
        let verifier = SignatureVerifier::new(vector.algorithm, vector.key).unwrap();
        verifier
            .verify(signing_input.as_bytes(), &signature_bytes)
            .unwrap();

        let changed_payload = format!("{header}.{payload}A.{signature}");
        assert_eq!(
            verifier.verify(changed_payload.as_bytes(), &signature_bytes),
            Err(SignatureError::InvalidSignature)
        );

        let mut changed_signature = signature_bytes;
        changed_signature[0] ^= 1;
        assert_eq!(
            verifier.verify(signing_input.as_bytes(), &changed_signature),
            Err(SignatureError::InvalidSignature)
        );
    }
}
