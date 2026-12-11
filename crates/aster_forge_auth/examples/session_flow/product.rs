//! The example product's part of the account flows: its `AccountHooks`. It keeps no rows of its
//! own (a real product locks and reads its profile row in `lock_profile_in`), mails nothing, and
//! writes the audit entries the flows name.

use aster_forge_audit::AuditLogCreate;
use aster_forge_auth::accounts::lifecycle::{AdminChange, ExpiredRegistration, Permission};
use aster_forge_auth::accounts::{Account, DeletedAccount};
use aster_forge_auth::flows::{
    AccountHooks, EmailCodePolicy, FlowAudit, FlowMail, FlowPolicy, MailFlow, MailPolicy,
    PasswordSignIn,
};
use aster_forge_auth::stage::{Account as AccountStage, Identity};
use aster_forge_auth::verification::{
    Allowance, AllowanceCount, AllowanceWindow, CodeAttempts, CodeDigits, CodePolicy,
    CooldownPeriod, Lifetime, TokenTtl,
};
use aster_forge_auth::{AccountId, AuthTxn};
use aster_forge_mail::MailOutboxCreate;
use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::identity::username::UsernamePolicy;

/// The example product.
pub struct Product;

/// What a request carries to the audit (a real product: the client address, its user agent).
#[derive(Clone)]
pub struct Request;

/// The example product's error: it mails nothing.
#[derive(Debug, thiserror::Error)]
#[error("the example product mails nothing")]
pub struct NoMail;

impl AccountHooks for Product {
    type Error = NoMail;
    type Profile = ();
    type Context = Request;

    async fn lock_profile_in(
        &self,
        _txn: &AuthTxn<'_, AccountStage>,
        _account: &Account,
    ) -> Result<Option<()>, NoMail> {
        Ok(Some(()))
    }

    async fn admits_in(
        &self,
        _txn: &AuthTxn<'_, AccountStage>,
        _account: &Account,
        _profile: &(),
        _flow: MailFlow,
    ) -> Result<bool, NoMail> {
        Ok(false)
    }

    fn flow_mail(
        &self,
        _mail: &FlowMail<'_>,
        _context: &Request,
    ) -> Result<MailOutboxCreate, NoMail> {
        Err(NoMail)
    }

    fn flow_audit(
        &self,
        audit: &FlowAudit<'_>,
        _context: &Request,
    ) -> Result<Option<AuditLogCreate>, NoMail> {
        Ok(Some(AuditLogCreate {
            idempotency_key: audit.idempotency_key().clone(),
            // The administrator, the account itself, or the system (`0`) for the command line.
            user_id: audit.actor().map_or(0, AccountId::get),
            action: audit.event().as_str().to_owned(),
            entity_type: "user".to_owned(),
            entity_id: Some(audit.account().id().get()),
            entity_name: None,
            details: None,
            ip_address: None,
            user_agent: None,
        }))
    }

    async fn remove_unactivated_in(
        &self,
        _txn: &AuthTxn<'_, AccountStage>,
        _account: &Account,
    ) -> Result<ExpiredRegistration, NoMail> {
        Ok(ExpiredRegistration::Remove)
    }

    async fn remove_credentials_in(
        &self,
        _txn: &AuthTxn<'_, Identity>,
        _account: &Account,
    ) -> Result<(), NoMail> {
        Ok(())
    }

    async fn account_deleted_in(
        &self,
        _txn: &AuthTxn<'_, Identity>,
        _account: &Account,
    ) -> Result<(), NoMail> {
        Ok(())
    }

    async fn admits_new_address_in(
        &self,
        _txn: &AuthTxn<'_, AccountStage>,
        _account: &Account,
        _address: &NormalizedEmail,
    ) -> Result<bool, NoMail> {
        Ok(true)
    }

    async fn account_recovered_in(
        &self,
        _txn: &AuthTxn<'_, Identity>,
        _account: &Account,
        _credentials_removed: bool,
    ) -> Result<(), NoMail> {
        Ok(())
    }

    #[cfg(feature = "mfa")]
    async fn email_code_factor_in(
        &self,
        _txn: &AuthTxn<'_, aster_forge_auth::stage::Flow>,
        _account: &Account,
    ) -> Result<bool, NoMail> {
        Ok(false)
    }

    async fn account_created_in(
        &self,
        _txn: &AuthTxn<'_, AccountStage>,
        _account: &Account,
        _display_name: Option<&str>,
        _context: &Request,
    ) -> Result<(), NoMail> {
        Ok(())
    }

    async fn may_delete_in(
        &self,
        _txn: &AuthTxn<'_, AccountStage>,
        _actor: Option<AccountId>,
        _target: &Account,
    ) -> Result<Permission, NoMail> {
        Ok(Permission::Allowed)
    }

    async fn may_release_name_in(
        &self,
        _txn: &AuthTxn<'_, AccountStage>,
        _actor: Option<AccountId>,
        _target: &DeletedAccount,
    ) -> Result<Permission, NoMail> {
        Ok(Permission::Allowed)
    }

    async fn may_administer_in(
        &self,
        _txn: &AuthTxn<'_, AccountStage>,
        _actor: Option<AccountId>,
        _target: &Account,
        _change: &AdminChange<'_>,
    ) -> Result<Permission, NoMail> {
        Ok(Permission::Allowed)
    }

    fn is_retryable(&self, _error: &NoMail) -> bool {
        false
    }
}

/// The flows' policy: password sign-in on, one mail of each kind a minute.
///
/// # Errors
///
/// When a bound is out of range (it isn't here).
pub fn policy() -> Result<FlowPolicy, Box<dyn std::error::Error>> {
    let allowance = || -> Result<Allowance, Box<dyn std::error::Error>> {
        Ok(Allowance::new(&[AllowanceWindow::new(
            AllowanceCount::try_from(1_u64)?,
            CooldownPeriod::try_from(60_u64)?,
        )])?)
    };
    let mail = || -> Result<MailPolicy, Box<dyn std::error::Error>> {
        Ok(MailPolicy::new(
            Lifetime::new(TokenTtl::secs::<3600>()),
            allowance()?,
            allowance()?,
        ))
    };
    Ok(FlowPolicy::new(
        UsernamePolicy::ASCII_4_TO_16,
        PasswordSignIn::Enabled,
        mail()?,
        mail()?,
        mail()?,
        EmailCodePolicy::new(
            CodePolicy::new(
                CodeDigits::new::<6>(),
                CodeAttempts::new::<3>(),
                Lifetime::new(TokenTtl::secs::<600>()),
            ),
            allowance()?,
        ),
        allowance()?,
    ))
}
