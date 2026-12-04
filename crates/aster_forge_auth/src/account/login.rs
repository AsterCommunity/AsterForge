//! [`LoginAccount`]: an account with its stored password hash, for the credential check.

use aster_forge_validation::login::LoginIdentifier;

use super::Account;

/// An account found by a login identifier, with its stored password hash, as
/// [`AccountPort::find_login_in`](crate::AccountPort::find_login_in) returns it. The hash leaves
/// it only through [`CredentialAccount`](crate::CredentialAccount), to
/// [`CredentialVerifier`](crate::CredentialVerifier); `Debug` hides it.
#[derive(Clone)]
pub struct LoginAccount {
    account: Account,
    password_hash: Option<String>,
    matched: Matched,
}

/// Which column the identifier matched.
#[derive(Clone, Copy, Debug)]
enum Matched {
    Username,
    Email,
}

impl LoginAccount {
    /// The account `identifier` found, with its stored password hash (`None` for an account
    /// without a local password). The stored hash is plain text: it may predate the current hash
    /// policy, or be corrupt, and the credential check handles both.
    #[must_use]
    pub fn new(
        identifier: &LoginIdentifier,
        account: Account,
        password_hash: Option<String>,
    ) -> Self {
        let matched = match identifier {
            LoginIdentifier::Username(_) => Matched::Username,
            LoginIdentifier::Email(_) => Matched::Email,
        };
        Self {
            account,
            password_hash,
            matched,
        }
    }

    /// The account.
    #[must_use]
    pub const fn account(&self) -> &Account {
        &self.account
    }

    /// The account, without its password hash.
    #[must_use]
    pub fn into_account(self) -> Account {
        self.account
    }
}

impl std::fmt::Debug for LoginAccount {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LoginAccount")
            .field("account", &self.account)
            .field("matched", &self.matched)
            .finish_non_exhaustive()
    }
}

impl crate::CredentialAccount for LoginAccount {
    /// The username or the confirmed address, whichever the identifier named.
    fn login_key(&self) -> &str {
        match self.matched {
            Matched::Username => self.account.username.as_str(),
            Matched::Email => self.account.email.as_str(),
        }
    }

    fn password_hash(&self) -> Option<&str> {
        self.password_hash.as_deref()
    }
}
