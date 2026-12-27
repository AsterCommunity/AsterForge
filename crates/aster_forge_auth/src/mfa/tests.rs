//! The primitives without a database: RFC 6238 vectors, the skew window and input forms, the
//! provisioning URI, recovery-code generation and hashing, and redaction. The store, the budget
//! and the tables are tested through the public API in `tests/mfa.rs`.

#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use aster_forge_db::clock::TxnClock;

use super::recovery::{RecoveryCodeHash, RecoveryCodes, normalize};
use super::totp::{TotpSecret, matching_step, parse_code, parse_code_chars, provisioning_uri};
use super::{DEFAULT_RECOVERY_CODES, MfaSecretKeys, MfaStore, SecondFactorBudget};
use super::{MAX_TOTP_LABEL_BYTES, MAX_TOTP_SECRET_BYTES, RECOVERY_CODE_CHARS, TOTP_STEP_SECONDS};

use crate::accounts::Held;
use crate::stage::Mfa;
use crate::{AuthTxn, Precedes};

use super::store::LegacyHook;

/// Pins the clock of the store's lock-taking work to [`TxnClock`] (#852): each call fails to
/// compile if its function goes back to `&Clock` or `&self`, where `now_unlocked` compiles.
#[expect(dead_code, reason = "a compile-time pin; it never runs")]
fn lock_taking_work_reads_a_txn_clock<'a, S: Precedes<Mfa> + 'a>(
    [replaced, staged, confirmed]: [Held<'a, S>; 3],
    txn: &'a AuthTxn<'a, Mfa>,
    keys: &'a MfaSecretKeys,
    clock: &'a TxnClock,
    budget: &'a SecondFactorBudget,
    legacy: &'a LegacyHook,
) -> impl Sized + 'a {
    (
        MfaStore::replace_recovery_code_rows(replaced, clock, legacy, DEFAULT_RECOVERY_CODES),
        MfaStore::use_recovery_code_row(txn, clock, legacy, budget, ""),
        MfaStore::stage_totp_row(staged, keys, clock, "", ""),
        MfaStore::confirm_totp_row(confirmed, keys, clock, budget, ""),
        MfaStore::verify_totp_row(txn, keys, clock, budget, ""),
    )
}

const RFC_SECRET: &[u8] = b"12345678901234567890";

impl TotpSecret {
    /// The code for the step containing `now_unix`.
    fn code_for_time(&self, now_unix: i64) -> Option<String> {
        let step = u64::try_from(now_unix.checked_div_euclid(TOTP_STEP_SECONDS)?).ok()?;
        self.code_at(step).map(|code| code.to_string())
    }
}

fn rfc() -> TotpSecret {
    TotpSecret::from_bytes(RFC_SECRET).expect("20 bytes")
}

/// RFC 6238 appendix B, SHA-1, truncated to six digits.
#[test]
fn rfc_6238_sha1_vectors_truncated_to_six_digits() {
    let secret = rfc();
    for (time, code) in [
        (59, "287082"),
        (1_111_111_109, "081804"),
        (1_111_111_111, "050471"),
        (1_234_567_890, "005924"),
        (2_000_000_000, "279037"),
        (20_000_000_000, "353130"),
    ] {
        assert_eq!(secret.code_for_time(time).as_deref(), Some(code), "{time}");
        assert_eq!(
            matching_step(&secret, code.as_bytes(), time),
            Some(time / TOTP_STEP_SECONDS),
            "{time}"
        );
    }
}

/// The current step and one step either side are accepted; two steps away is not, on both
/// sides, and the step boundary is exact to the second.
#[test]
fn the_skew_window_is_one_step_either_side_and_no_more() {
    let secret = rfc();
    let now = 1_800_000_015; // step 60_000_000, 15 s into it
    let step = now / TOTP_STEP_SECONDS;
    let code_of = |step: i64| {
        secret
            .code_for_time(step * TOTP_STEP_SECONDS)
            .expect("code")
    };
    for (offset, accepted) in [(-2, false), (-1, true), (0, true), (1, true), (2, false)] {
        let code = code_of(step + offset);
        assert_eq!(
            matching_step(&secret, code.as_bytes(), now),
            accepted.then_some(step + offset),
            "offset {offset}"
        );
    }
    // The first and last second of a step see the same window.
    let first = step * TOTP_STEP_SECONDS;
    let last = first + TOTP_STEP_SECONDS - 1;
    for now in [first, last] {
        assert!(
            matching_step(&secret, code_of(step - 1).as_bytes(), now).is_some(),
            "{now}"
        );
        assert!(
            matching_step(&secret, code_of(step - 2).as_bytes(), now).is_none(),
            "{now}"
        );
        assert!(
            matching_step(&secret, code_of(step + 1).as_bytes(), now).is_some(),
            "{now}"
        );
        assert!(
            matching_step(&secret, code_of(step + 2).as_bytes(), now).is_none(),
            "{now}"
        );
    }
    // One second later the window moves: step − 1 drops out, step + 2 comes in.
    let next = last + 1;
    assert!(matching_step(&secret, code_of(step - 1).as_bytes(), next).is_none());
    assert!(matching_step(&secret, code_of(step + 2).as_bytes(), next).is_some());
}

/// The RFC key's steps 62 075 368 and 62 075 369 both produce `235522` (found by searching the
/// steps from 60 000 000 on). With both in the window the latest one is the match, whichever
/// edge of the window they sit at: recording it is what keeps the digits from being accepted
/// again once the window moves on.
#[test]
fn a_code_shared_by_two_steps_matches_the_later_one() {
    const FIRST: i64 = 62_075_368;
    let secret = rfc();
    let code = |step: i64| {
        secret
            .code_for_time(step * TOTP_STEP_SECONDS)
            .expect("code")
    };
    assert_eq!(code(FIRST).as_str(), "235522");
    assert_eq!(code(FIRST + 1).as_str(), "235522");
    for current in [FIRST, FIRST + 1] {
        for second in [0, TOTP_STEP_SECONDS - 1] {
            assert_eq!(
                matching_step(&secret, b"235522", current * TOTP_STEP_SECONDS + second),
                Some(FIRST + 1),
                "current step {current}"
            );
        }
    }
    // Only the earlier step in the window: it is the match.
    assert_eq!(
        matching_step(&secret, b"235522", (FIRST - 1) * TOTP_STEP_SECONDS),
        Some(FIRST)
    );
}

/// Before the epoch nothing matches; at the epoch only steps 0 and 1 exist.
#[test]
fn negative_times_never_match_and_the_epoch_has_no_negative_step() {
    let secret = rfc();
    let step0 = secret.code_for_time(0).expect("code");
    let step1 = secret.code_for_time(30).expect("code");
    assert_eq!(matching_step(&secret, step0.as_bytes(), -1), None);
    assert_eq!(matching_step(&secret, step0.as_bytes(), 0), Some(0));
    assert_eq!(matching_step(&secret, step1.as_bytes(), 0), Some(1));
}

/// A code typed with spaces anywhere is the same code; anything else that is not six ASCII
/// digits is not a code.
#[test]
fn codes_are_six_digits_with_whitespace_ignored() {
    for (input, parsed) in [
        ("287082", Some("287082")),
        (" 287 082 ", Some("287082")),
        ("287\t082\n", Some("287082")),
        ("2 8 7 0 8 2", Some("287082")),
        ("000000", Some("000000")),
        ("28708", None),
        ("2870821", None),
        ("28708a", None),
        ("287-082", None),
        ("２８７０８２", None),
        ("", None),
        ("      ", None),
        // A seventh digit or a stray character stops parsing at once, however long the input.
        ("1234567890", None),
        ("123456 7", None),
        ("123456x", None),
    ] {
        assert_eq!(
            parse_code(input).map(|code| String::from_utf8(code.to_vec()).expect("digits")),
            parsed.map(str::to_owned),
            "{input:?}"
        );
    }
}

/// Review regression (local round 1): parsing stops at the seventh digit or the first stray
/// character, so an oversized input is never read to its end, let alone copied.
#[test]
fn parsing_stops_at_the_seventh_digit() {
    let past_the_end =
        || std::iter::from_fn(|| -> Option<char> { panic!("read past the point of rejection") });
    assert_eq!(
        parse_code_chars("1234567".chars().chain(past_the_end())),
        None
    );
    assert_eq!(
        parse_code_chars("12 3x".chars().chain(past_the_end())),
        None
    );
    assert_eq!(
        parse_code_chars("123 456".chars()).map(|code| *code),
        Some(*b"123456")
    );
}

/// A wrong secret never matches the right code.
#[test]
fn another_secret_does_not_match() {
    let code = rfc().code_for_time(59).expect("code");
    let other = TotpSecret::from_bytes(b"09876543210987654321").expect("20 bytes");
    assert_eq!(matching_step(&other, code.as_bytes(), 59), None);
}

/// Stored secrets are 16 to 64 bytes.
#[test]
fn stored_secrets_are_16_to_64_bytes() {
    for (length, valid) in [
        (0, false),
        (15, false),
        (16, true),
        (20, true),
        (64, true),
        (65, false),
    ] {
        assert_eq!(
            TotpSecret::from_bytes(&vec![7_u8; length]).is_some(),
            valid,
            "{length}"
        );
    }
    let generated = TotpSecret::generate();
    assert_eq!(generated.expose_bytes().len(), super::TOTP_SECRET_BYTES);
    assert_ne!(
        generated.expose_bytes(),
        TotpSecret::generate().expose_bytes()
    );
}

/// The URI is byte for byte what `AsterDrive` produces for the same labels and secret
/// (`urlencoding`: everything but RFC 3986 unreserved characters is percent-encoded).
#[test]
fn provisioning_uris_match_asterdrive() {
    assert_eq!(
        provisioning_uri(&rfc(), "AsterDrive", "alice@example.com").as_str(),
        "otpauth://totp/AsterDrive:alice%40example.com?secret=GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ&issuer=AsterDrive&algorithm=SHA1&digits=6&period=30"
    );
    assert_eq!(
        provisioning_uri(&rfc(), "Aster Drive", "a.b-c_d~e/f?g&h=ü").as_str(),
        "otpauth://totp/Aster%20Drive:a.b-c_d~e%2Ff%3Fg%26h%3D%C3%BC?secret=GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ&issuer=Aster%20Drive&algorithm=SHA1&digits=6&period=30"
    );
}

/// The URI's buffer is reserved at its full length before the secret is written, so it never
/// grows (a growth would leave an unzeroed copy of the secret in the freed buffer): with the
/// longest issuer and account labels, each character percent-encoded, writing into the reserved
/// buffer keeps its allocation (same pointer and capacity) and fills exactly the reserved length.
#[test]
fn provisioning_uris_never_reallocate() {
    let label = "ü".repeat(MAX_TOTP_LABEL_BYTES / 2);
    assert!(label.len() <= MAX_TOTP_LABEL_BYTES);
    for (issuer, account) in [
        (label.as_str(), label.as_str()),
        (label.as_str(), "a"),
        ("a", label.as_str()),
        ("AsterDrive", "alice@example.com"),
    ] {
        for secret in [
            rfc(),
            TotpSecret::from_bytes(&[7; MAX_TOTP_SECRET_BYTES]).expect("secret"),
        ] {
            let reserved = super::totp::provisioning_uri_len(&secret, issuer, account);
            let mut buffer = String::with_capacity(reserved);
            let (pointer, capacity) = (buffer.as_ptr(), buffer.capacity());
            super::totp::write_provisioning_uri(&mut buffer, &secret, issuer, account);
            assert_eq!(
                buffer.as_ptr(),
                pointer,
                "{issuer:?} {account:?}: reallocated"
            );
            assert_eq!(buffer.capacity(), capacity, "{issuer:?} {account:?}: grew");
            assert_eq!(buffer.len(), reserved, "{issuer:?} {account:?}: length");
            assert_eq!(
                provisioning_uri(&secret, issuer, account).as_str(),
                buffer,
                "{issuer:?} {account:?}"
            );
        }
    }
}

/// Generation gives the requested number of distinct codes in display form, and their hashes
/// in the same order.
#[test]
fn recovery_codes_are_drawn_in_the_alphabet_they_are_read_in() {
    let encoder = data_encoding::BASE32_NOPAD.specification().symbols;
    assert_eq!(encoder.as_bytes(), super::recovery::BASE32_ALPHABET);
}

#[test]
fn recovery_code_generation_gives_distinct_codes_and_their_hashes() {
    for count in [
        super::RecoveryCodeCount::new::<1>(),
        super::DEFAULT_RECOVERY_CODES,
        super::RecoveryCodeCount::new::<32>(),
    ] {
        let (codes, hashes) = RecoveryCodes::generate(count);
        let count = count.get::<usize>();
        let shown = codes.codes();
        assert_eq!(shown.len(), count);
        assert_eq!(hashes.len(), count);
        for (code, hash) in shown.iter().zip(&hashes) {
            assert_eq!(code.len(), RECOVERY_CODE_CHARS + 3, "{code}");
            assert!(
                code.split('-').all(|group| group.len() == 4
                    && group
                        .bytes()
                        .all(|byte| byte.is_ascii_uppercase() || (b'2'..=b'7').contains(&byte))),
                "{code}"
            );
            assert_eq!(RecoveryCodeHash::from_input(code).as_ref(), Some(hash));
        }
        let distinct: std::collections::HashSet<_> =
            hashes.iter().map(RecoveryCodeHash::as_str).collect();
        assert_eq!(distinct.len(), count);
    }
}

/// Input forms of one code hash alike; anything else is not a code. The hash is a persistence
/// contract: this value is what the table stores for this code.
#[test]
fn recovery_code_input_is_normalized_and_the_hash_is_pinned() {
    let hash = RecoveryCodeHash::from_input("ABCD-EFGH-2345-6723").expect("a code");
    assert_eq!(
        hash.as_str(),
        aster_forge_crypto::sha256_hex(
            b"com.astercosm.forge.auth.mfa/recovery-code/v1\nABCDEFGH23456723"
        )
    );
    // The same value, computed outside Rust.
    assert_eq!(
        hash.as_str(),
        "7850bfc1259c6be9de1a817c690d912daedcc9a155e2dd82a9e8885920d3be7e"
    );
    assert_eq!(hash.as_str().len(), 64);
    for same in [
        "ABCDEFGH23456723",
        "abcd-efgh-2345-6723",
        " abcd efgh 2345 6723 ",
        "A-B-C-D-E-F-G-H-2-3-4-5-6-7-2-3",
        "abcd\tefgh\n23456723",
    ] {
        assert_eq!(
            RecoveryCodeHash::from_input(same).as_ref(),
            Some(&hash),
            "{same:?}"
        );
    }
    for invalid in [
        "",
        "ABCD-EFGH-2345-672",
        "ABCD-EFGH-2345-67231",
        "ABCD-EFGH-2345-6781", // 8 and 1 are not base32
        "ABCD_EFGH_2345_6723",
        "ÀBCD-EFGH-2345-6723",
    ] {
        assert_eq!(RecoveryCodeHash::from_input(invalid), None, "{invalid:?}");
    }
}

/// Review regression (local round 2): recovery-code normalization stops at the seventeenth
/// character or the first invalid one, so an oversized input is never read to its end.
#[test]
fn recovery_code_normalization_stops_at_the_seventeenth_character() {
    let past_the_end =
        || std::iter::from_fn(|| -> Option<char> { panic!("read past the point of rejection") });
    assert_eq!(
        normalize("ABCDEFGH234567234".chars().chain(past_the_end())).map(|code| *code),
        None
    );
    assert_eq!(
        normalize("ABCD-1".chars().chain(past_the_end())).map(|code| *code),
        None
    );
    assert_eq!(
        normalize("abcd-efgh-2345-6723".chars()).map(|code| *code),
        Some(*b"ABCDEFGH23456723")
    );
}

/// Secrets, codes and hashes never show in `Debug`.
#[test]
fn secrets_and_codes_are_redacted() {
    assert_eq!(format!("{:?}", rfc()), "TotpSecret(..)");
    let (codes, hashes) = RecoveryCodes::generate(super::RecoveryCodeCount::new::<2>());
    let shown = format!("{codes:?}");
    assert!(shown.contains("count: 2"), "{shown}");
    for code in codes.codes() {
        assert!(!shown.contains(code), "{shown}");
    }
    assert_eq!(format!("{:?}", hashes[0]), "RecoveryCodeHash(..)");
}

/// A database failure prints no driver text: not in `Display`, `Debug` or any source (#261).
#[test]
fn database_errors_print_no_driver_text() {
    let error = super::MfaStoreError::from(aster_forge_db::DbError::from(sea_orm::DbErr::Custom(
        "driver says totp secret JBSWY3DP".to_owned(),
    )));
    assert_eq!(error.to_string(), "the MFA database operation failed");
    let mut shown = format!("{error:?}");
    let mut next: Option<&(dyn std::error::Error + 'static)> = Some(&error);
    while let Some(error) = next {
        shown.push_str(&error.to_string());
        next = error.source();
    }
    assert!(!shown.contains("JBSWY3DP"), "{shown}");
}
