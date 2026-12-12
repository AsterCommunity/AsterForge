//! The rule new passwords meet: Forge's floor, plus the product's one optional rule.

/// The rule a new password meets, the one a verifier holds
/// ([`CredentialVerifier::password_policy`](crate::credentials::CredentialVerifier::password_policy)):
///
/// - Forge's floor, always enforced: 8 to 128 characters, each printable ASCII (`0x20` space to
///   `0x7E` `~`, 47, 2026-12-12). Control characters and anything outside ASCII are refused, so
///   a password is typed the same on every keyboard and input method, and its length is its
///   byte count. Spaces count like any other character; nothing is trimmed. NIST SP 800-63B asks
///   for a minimum of at least 8 and a maximum of at least 64.
/// - Then the product's rule, if it gave one
///   ([`CredentialVerifier::with_password_rule`](crate::credentials::CredentialVerifier::with_password_rule)):
///   its complexity requirements. None by default.
///
/// A password is checked, never changed: whoever hashes it hashes it as given. Only new
/// passwords are checked; a sign-in applies no rule, so a stored password set before (non-ASCII,
/// longer) keeps signing in.
#[derive(Debug, Clone, Copy)]
pub struct PasswordPolicy {
    rule: Option<Rule>,
}

/// A product's password rule (`CredentialVerifier::with_password_rule`).
type Rule = fn(&str) -> Result<(), PasswordRuleViolation>;

/// Fewest characters Forge's floor allows.
const MIN_CHARS: u32 = 8;
/// Most characters Forge's floor allows.
const MAX_CHARS: u32 = 128;

impl PasswordPolicy {
    /// The floor alone: what a verifier holds until the product gives a rule.
    pub(crate) const FLOOR: Self = Self { rule: None };

    /// The floor and `rule`.
    pub(crate) const fn with_rule(rule: Rule) -> Self {
        Self { rule: Some(rule) }
    }

    /// Whether `password` may become an account's password: Forge's floor first, then the
    /// product's rule. Request validators check with this, the verifier's policy, never their
    /// own copy.
    ///
    /// # Errors
    ///
    /// [`PasswordRejected::Floor`] outside the floor (too short, too long or another character
    /// alike), else [`PasswordRejected::Rule`] with the code the product's rule answered.
    pub fn check(&self, password: &str) -> Result<(), PasswordRejected> {
        let printable = password.bytes().all(|byte| (0x20..=0x7e).contains(&byte));
        let length_ok = u32::try_from(password.len())
            .is_ok_and(|length| (MIN_CHARS..=MAX_CHARS).contains(&length));
        if !(printable && length_ok) {
            return Err(PasswordRejected::Floor {
                min: MIN_CHARS,
                max: MAX_CHARS,
            });
        }
        match self.rule {
            Some(rule) => rule(password).map_err(PasswordRejected::Rule),
            None => Ok(()),
        }
    }
}

/// The product's rule refused a password: a stable code the product maps to its own message
/// (`needs_digit`, say). It never holds the password.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PasswordRuleViolation {
    code: &'static str,
}

impl PasswordRuleViolation {
    /// A refusal with the product's stable `code`.
    #[must_use]
    pub const fn new(code: &'static str) -> Self {
        Self { code }
    }

    /// The product's code.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        self.code
    }
}

/// A new password the [`PasswordPolicy`] refused, and which part refused it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PasswordRejected {
    /// Outside Forge's floor: too short, too long, or a character outside printable ASCII. One
    /// answer for all three.
    #[error("the password must be {min} to {max} printable ASCII characters")]
    Floor {
        /// Fewest characters allowed.
        min: u32,
        /// Most characters allowed.
        max: u32,
    },
    /// The product's rule refused it, with its code.
    #[error("the password breaks the product's password rule")]
    Rule(PasswordRuleViolation),
}

#[cfg(test)]
mod tests;
