//! New passwords: how long they must be, counted in Unicode code points after NFC
//! normalization (NIST SP 800-63B §3.1.1.2).
//!
//! Counting only: the password itself is never normalized here, and whoever hashes it hashes it
//! as given, so a stored hash made from any input keeps verifying with that same input.

use crate::unicode::nfc;

/// The length a new password must have, in Unicode code points of its NFC form: a password
/// typed as `e` + combining acute and one typed as precomposed `é` have the same length, and a
/// CJK character counts as one, not as its three UTF-8 bytes.
///
/// One policy, 8 to 128 code points ([`PasswordPolicy::default`]): NIST SP 800-63B asks for a
/// minimum of at least 8 and a maximum of at least 64. No composition rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PasswordPolicy {
    min: u32,
    max: u32,
}

impl Default for PasswordPolicy {
    /// 8 to 128 code points.
    fn default() -> Self {
        Self { min: 8, max: 128 }
    }
}

impl PasswordPolicy {
    /// Fewest code points a new password may have.
    #[must_use]
    pub const fn min(&self) -> u32 {
        self.min
    }

    /// Most code points a new password may have.
    #[must_use]
    pub const fn max(&self) -> u32 {
        self.max
    }

    /// Whether `password` may become an account's password: its NFC form has `min..=max` code
    /// points. Whitespace counts like any other character and nothing is trimmed.
    ///
    /// ```
    /// use aster_forge_validation::identity::password::PasswordPolicy;
    ///
    /// let policy = PasswordPolicy::default();
    /// assert!(policy.check("correct horse").is_ok());
    /// // Three CJK characters are nine UTF-8 bytes but three code points.
    /// assert!(policy.check("密码好").is_err());
    /// ```
    ///
    /// # Errors
    ///
    /// [`PasswordRejected`] with the policy's bounds, too short or too long alike.
    pub fn check(&self, password: &str) -> Result<(), PasswordRejected> {
        let length = nfc(password).chars().count();
        let within =
            u32::try_from(length).is_ok_and(|length| (self.min..=self.max).contains(&length));
        if within { Ok(()) } else { Err(self.rejected()) }
    }

    /// The answer for a password outside this policy.
    #[must_use]
    pub const fn rejected(&self) -> PasswordRejected {
        PasswordRejected {
            min: self.min,
            max: self.max,
        }
    }
}

/// A new password outside its [`PasswordPolicy`]. One answer for too short and too long: map it
/// to one stable code, with the bounds for the message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the password must be {min} to {max} characters long")]
pub struct PasswordRejected {
    min: u32,
    max: u32,
}

impl PasswordRejected {
    /// Fewest code points the policy allows.
    #[must_use]
    pub const fn min(&self) -> u32 {
        self.min
    }

    /// Most code points the policy allows.
    #[must_use]
    pub const fn max(&self) -> u32 {
        self.max
    }
}

#[cfg(test)]
mod tests;
