//! Recovery codes: generation, normalization and the stored hash.

use zeroize::Zeroizing;

use crate::shared::setting::RecoveryCodeCount;

/// Characters in a recovery code: 16 base32 characters, 80 random bits.
pub const RECOVERY_CODE_CHARS: usize = 16;
/// The usual number of recovery codes: 10.
pub const DEFAULT_RECOVERY_CODES: RecoveryCodeCount = RecoveryCodeCount::new::<10>();

pub(super) const BASE32_ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
const GROUP: usize = 4;
/// The random bytes a code encodes: five bits a character.
const RECOVERY_CODE_BYTES: usize = RECOVERY_CODE_CHARS * 5 / 8;
const _: () = assert!(RECOVERY_CODE_BYTES * 8 == RECOVERY_CODE_CHARS * 5);
/// Domain separation of the stored hash; a persistence contract.
const HASH_PREFIX: &str = "com.astercosm.forge.auth.mfa/recovery-code/v1\n";

/// The stored form of a recovery code: the lowercase hex SHA-256 of its normalized text under a
/// fixed prefix. With 80 random bits per code, a fast hash is enough: there is nothing to
/// brute-force offline in reasonable time, and the hash is looked up by index and consumed by
/// one conditional update.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct RecoveryCodeHash(String);

impl RecoveryCodeHash {
    /// Hashes user input: whitespace and `-` are ignored and letters uppercased. `None` when
    /// the rest is not [`RECOVERY_CODE_CHARS`] base32 characters, so malformed input never
    /// reaches the store.
    pub(crate) fn from_input(input: &str) -> Option<Self> {
        normalize(input.chars()).map(|normalized| Self::of_normalized(&normalized))
    }

    /// The hash of a normalized code, fed in pieces so no plaintext copy is made.
    fn of_normalized(normalized: &[u8; RECOVERY_CODE_CHARS]) -> Self {
        let mut hasher = aster_forge_crypto::Sha256Hasher::new();
        hasher
            .update(HASH_PREFIX.as_bytes())
            .update(&normalized[..]);
        Self(hasher.finalize_hex())
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    pub(crate) fn into_string(self) -> String {
        self.0
    }
}

/// The normalized code in a fixed, zeroed buffer: whitespace and `-` are skipped and letters
/// uppercased; anything else, or a seventeenth code character, stops at once with `None`. The
/// memory used is fixed and the input is never copied, but skipped characters cost a scan:
/// sixteen valid characters followed by any number of separators are read to the end (linear in
/// the input, which the product bounds).
pub(crate) fn normalize(
    characters: impl IntoIterator<Item = char>,
) -> Option<Zeroizing<[u8; RECOVERY_CODE_CHARS]>> {
    let mut normalized = Zeroizing::new([0_u8; RECOVERY_CODE_CHARS]);
    let mut slots = normalized.iter_mut();
    for character in characters {
        if character.is_whitespace() || character == '-' {
            continue;
        }
        let byte = u8::try_from(character.to_ascii_uppercase()).ok()?;
        if !BASE32_ALPHABET.contains(&byte) {
            return None;
        }
        // No slot left: one character too many.
        *slots.next()? = byte;
    }
    let full = slots.next().is_none();
    full.then_some(normalized)
}

impl std::fmt::Debug for RecoveryCodeHash {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("RecoveryCodeHash(..)")
    }
}

/// A freshly generated set of recovery codes, in display form (`XXXX-XXXX-XXXX-XXXX`). Show them
/// to the user once: only their hashes are stored. `Debug` shows the count only, and the codes
/// are zeroed on drop.
#[must_use = "the plaintext codes exist only here"]
pub struct RecoveryCodes {
    codes: Vec<Zeroizing<String>>,
}

impl RecoveryCodes {
    /// `count` distinct codes and their hashes, in the same order. Each code is drawn into a
    /// zeroed buffer and its display form written straight into a zeroed string: no plaintext
    /// copy outlives this call unzeroed.
    pub(crate) fn generate(count: RecoveryCodeCount) -> (Self, Vec<RecoveryCodeHash>) {
        use rand::RngExt as _;
        // At most 32: it fits `usize`.
        let count = count.get::<usize>();
        let mut rng = rand::rng();
        let mut codes: Vec<Zeroizing<String>> = Vec::with_capacity(count);
        let mut hashes: Vec<RecoveryCodeHash> = Vec::with_capacity(count);
        while codes.len() < count {
            // 80 random bits as 16 base32 characters: each character is uniform over the
            // alphabet.
            let mut random = Zeroizing::new([0_u8; RECOVERY_CODE_BYTES]);
            rng.fill(&mut random[..]);
            let mut normalized = Zeroizing::new([0_u8; RECOVERY_CODE_CHARS]);
            data_encoding::BASE32_NOPAD.encode_mut(&random[..], &mut normalized[..]);
            let hash = RecoveryCodeHash::of_normalized(&normalized);
            if hashes.contains(&hash) {
                continue;
            }
            let mut display = Zeroizing::new(String::with_capacity(
                RECOVERY_CODE_CHARS + RECOVERY_CODE_CHARS / GROUP - 1,
            ));
            for (index, byte) in normalized.iter().enumerate() {
                if index > 0 && index % GROUP == 0 {
                    display.push('-');
                }
                display.push(char::from(*byte));
            }
            codes.push(display);
            hashes.push(hash);
        }
        (Self { codes }, hashes)
    }

    /// The codes to show, in display form.
    #[must_use]
    pub fn codes(&self) -> Vec<&str> {
        self.codes.iter().map(|code| code.as_str()).collect()
    }
}

impl std::fmt::Debug for RecoveryCodes {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RecoveryCodes")
            .field("count", &self.codes.len())
            .finish_non_exhaustive()
    }
}
