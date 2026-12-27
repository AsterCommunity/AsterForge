//! What the test product does inside a flow's transaction: its `AccountHooks`, recording what it
//! saw in [`Record`].
#![expect(
    clippy::arithmetic_side_effects,
    clippy::map_err_ignore,
    reason = "test code: a panic fails the test"
)]

use super::*;
use aster_forge_auth::accounts::DeletedAccount;
use aster_forge_auth::flows::{LinkPage, PurgeStep};
use aster_forge_db::transaction::{TransactionEffects, TransactionOutcome};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::LazyLock;

use aster_forge_utils::net::{OriginFields, Scheme, TrustedProxies};
use aster_forge_utils::url::{PublicSiteOrigins, RequestOrigin};

/// The test product's link page.
pub(super) const LINK_PAGE: LinkPage = LinkPage::new("/link");

/// The test product's first public origin, the one [`&REQUEST`] names.
pub(super) const ORIGIN: &str = "https://accounts.example.test";

/// The test product's second public origin.
pub(super) const OTHER_ORIGIN: &str = "https://other.example.test";

/// The origin of the test requests: the first configured one.
pub(super) static REQUEST: LazyLock<RequestOrigin> =
    LazyLock::new(|| origin_of(Scheme::Https, "accounts.example.test"));

/// The origin a request over `scheme` with `Host: host` comes in on, from a client (no trusted
/// proxy), as the client-address middleware resolves it.
pub(super) fn origin_of(scheme: Scheme, host: &str) -> RequestOrigin {
    TrustedProxies::default().request_origin(
        IpAddr::V4(Ipv4Addr::new(203, 0, 113, 9)),
        OriginFields {
            scheme,
            host: Some(host),
            forwarded_proto: None,
            forwarded_host: None,
        },
    )
}

/// The policy's public origins: [`ORIGIN`], then [`OTHER_ORIGIN`].
pub(super) fn origins() -> PublicSiteOrigins {
    format!(r#"["{ORIGIN}", "{OTHER_ORIGIN}"]"#)
        .parse()
        .expect("origins")
}

/// The secret of a link mail's payload, after checking that its URL is the origin, the page and
/// the secret in the fragment, and nothing else. A superseded row's payload is cleared: no URL,
/// and an empty secret.
pub(super) fn linked(payload: &serde_json::Value) -> String {
    let link = payload["link"].as_str().unwrap_or_default().to_owned();
    match payload["url"].as_str() {
        Some(url) => assert_eq!(url, format!("{ORIGIN}/link#token={link}")),
        None => assert_eq!(link, ""),
    }
    link
}

/// The value of `key` in a link URL's fragment.
pub(super) fn fragment_value(url: &str, key: &str) -> String {
    let (_, fragment) = url.split_once('#').expect("a fragment");
    fragment
        .split('&')
        .find_map(|pair| pair.strip_prefix(key)?.strip_prefix('='))
        .expect("the key")
        .to_owned()
}

impl AccountHooks for Hooks {
    type Error = HookFailed;
    type Profile = ();
    type Context = &'static str;
    type PurgeEffects = Purged;

    async fn lock_profile_in(
        &self,
        txn: TransactionRef<'_>,
        account: &Account,
    ) -> Result<Option<()>, HookFailed> {
        self.0.profile_locks.fetch_add(1, Ordering::SeqCst);
        if self.0.profile_row_lock.load(Ordering::SeqCst) {
            txn.execute_sql(&format!(
                "SELECT id FROM product_profiles WHERE id = {} FOR UPDATE",
                account.id().get()
            ))
            .await
            .map_err(|_| HookFailed { retryable: false })?;
        }
        let gate = self.0.gate.lock().expect("gate").clone();
        if let Some(gate) = gate {
            let _permit = gate.acquire().await.expect("gate");
        }
        let sleep = *self.0.profile_sleep.lock().expect("sleep");
        if let Some(sleep) = sleep {
            tokio::time::sleep(sleep).await;
        }
        let panics = *self.0.panic_for.lock().expect("panic") == Some(account.id());
        assert!(!panics, "the product's hook panicked");
        let missing = self
            .0
            .no_profile
            .lock()
            .expect("profiles")
            .contains(&account.id());
        Ok((!missing).then_some(()))
    }

    async fn admits_in(
        &self,
        _txn: TransactionRef<'_>,
        account: &Account,
        _profile: &(),
        _flow: MailFlow,
    ) -> Result<bool, HookFailed> {
        self.0.admissions_entered.fetch_add(1, Ordering::SeqCst);
        let gate = self.0.admission_gate.lock().expect("gate").clone();
        if let Some(gate) = gate {
            let _permit = gate.acquire().await.expect("gate");
        }
        let refused = self
            .0
            .not_admitted
            .lock()
            .expect("admission")
            .contains(&account.id());
        Ok(!refused)
    }

    async fn has_passkey(&self, account: &Account) -> Result<bool, HookFailed> {
        tokio::task::yield_now().await;
        if self.0.fail_passkey.load(Ordering::SeqCst) {
            return Err(HookFailed { retryable: false });
        }
        Ok(self
            .0
            .passkeys
            .lock()
            .expect("passkeys")
            .contains(&account.id()))
    }

    fn flow_mail(
        &self,
        mail: &FlowMail<'_>,
        profile: Option<&()>,
        _context: &&'static str,
    ) -> Result<MailOutboxCreate, HookFailed> {
        self.0.mail_attempts.fetch_add(1, Ordering::SeqCst);
        self.0
            .mail_profiles
            .lock()
            .expect("profiles")
            .push(profile.is_some());
        let failing = self.0.failing_mails.load(Ordering::SeqCst);
        if failing > 0 {
            self.0.failing_mails.store(failing - 1, Ordering::SeqCst);
            return Err(HookFailed { retryable: true });
        }
        let payload = match mail {
            FlowMail::Link(link) => serde_json::json!({
                "url": link.url(LINK_PAGE),
                "link": fragment_value(&link.url(LINK_PAGE), "token"),
                "expires_at": link.expires_at().timestamp(),
                "repeat": link.is_repeat(),
            }),
            FlowMail::AddressTaken(_)
            | FlowMail::PasswordChanged(_)
            | FlowMail::AddressInUse(_)
            | FlowMail::EmailChanged(_) => serde_json::json!({}),
            #[cfg(feature = "mfa")]
            FlowMail::SecondFactorRemoved(_) => serde_json::json!({}),
            #[cfg(feature = "external")]
            FlowMail::SignInMethodAdded(_) => serde_json::json!({}),
            #[cfg(feature = "external")]
            FlowMail::ExternalMailStep(step) => serde_json::json!({
                "url": step.url(LINK_PAGE),
                "link": fragment_value(&step.url(LINK_PAGE), "token"),
                "expires_at": step.expires_at().timestamp(),
            }),
            #[cfg(feature = "invitations")]
            FlowMail::Invitation(invitation) => serde_json::json!({
                "url": invitation.url(LINK_PAGE),
                "link": fragment_value(&invitation.url(LINK_PAGE), "token"),
                "expires_at": invitation.expires_at().timestamp(),
            }),
            #[cfg(feature = "mfa")]
            FlowMail::EmailCode(code) => serde_json::json!({
                "code": code.code(),
                "expires_at": code.expires_at().timestamp(),
            }),
        };
        let template_code = match mail {
            FlowMail::Link(link) => template(link.flow()),
            FlowMail::AddressTaken(_) => template(MailFlow::AddressTaken),
            FlowMail::PasswordChanged(_) => PASSWORD_CHANGED,
            #[cfg(feature = "mfa")]
            FlowMail::SecondFactorRemoved(_) => SECOND_FACTOR_REMOVED,
            FlowMail::AddressInUse(_) => MailTemplateCode::new("address_in_use"),
            FlowMail::EmailChanged(_) => MailTemplateCode::new("email_changed"),
            #[cfg(feature = "mfa")]
            FlowMail::EmailCode(_) => MailTemplateCode::new("email_code"),
            #[cfg(feature = "external")]
            FlowMail::ExternalMailStep(_) => MailTemplateCode::new("external_mail_step"),
            #[cfg(feature = "external")]
            FlowMail::SignInMethodAdded(_) => MailTemplateCode::new("sign_in_method_added"),
            #[cfg(feature = "invitations")]
            FlowMail::Invitation(_) => MailTemplateCode::new("invitation"),
        };
        let stray = self.0.stray_row.load(Ordering::SeqCst);
        Ok(MailOutboxCreate {
            idempotency_key: if stray {
                "product:password_reset".to_owned()
            } else {
                mail.idempotency_key().as_str().to_owned()
            },
            template_code,
            to_address: if stray {
                "attacker@example.com".to_owned()
            } else {
                mail.recipient().to_owned()
            },
            to_name: None,
            payload_json: payload.to_string().into(),
            // Forge decides the supersede of a flow's mail (#149): the hook's choice is overridden.
            supersede: MailSupersede::Never,
        })
    }

    fn flow_audit(
        &self,
        audit: &FlowAudit<'_>,
        context: &&'static str,
    ) -> Result<Option<AuditLogCreate>, HookFailed> {
        let failing = self.0.failing_audits.load(Ordering::SeqCst);
        if failing > 0 {
            self.0.failing_audits.store(failing - 1, Ordering::SeqCst);
            return Err(HookFailed { retryable: false });
        }
        if let (AccountEvent::Administered(action), AuditedAccount::Live(account)) =
            (audit.event(), audit.account())
        {
            self.0
                .audited_live
                .lock()
                .expect("audited")
                .push((action, account.status()));
        }
        if let (AccountEvent::Administered(action), AuditedAccount::Deleted(account)) =
            (audit.event(), audit.account())
        {
            self.0
                .audited_deleted
                .lock()
                .expect("audited")
                .push((action, account.username().to_owned()));
        }
        if self.0.audit_off.load(Ordering::SeqCst) {
            return Ok(None);
        }
        Ok(Some(AuditLogCreate {
            idempotency_key: audit.idempotency_key().clone(),
            // The administrator for an administrative change, else the account.
            user_id: audit
                .actor()
                .or(audit.account().id())
                .map_or(0, AccountId::get),
            action: audit.event().as_str().to_owned(),
            entity_type: "user".to_owned(),
            entity_id: audit.account().id().map(AccountId::get),
            // A refused creation is named by the username it asked for, a refused invitation by
            // the address.
            entity_name: match audit.account() {
                AuditedAccount::NotCreated(new) => Some(new.username.as_str().to_owned()),
                #[cfg(feature = "invitations")]
                AuditedAccount::NotInvited(email) => Some(email.as_str().to_owned()),
                AuditedAccount::Live(_) | AuditedAccount::Deleted(_) => None,
            },
            details: None,
            ip_address: None,
            user_agent: Some((*context).to_owned()),
        }))
    }

    /// Records what it was asked (the actor and the action); refuses everything while
    /// `refuse_admin` is set, and renames while `refuse_rename` is; reads the invitations first
    /// while `admin_reads` is. A product's one rule for every request, as a `match`.
    fn may_administer_in(
        &self,
        txn: TransactionRef<'_>,
        actor: AdminActor,
        request: AdminRequest<'_>,
    ) -> impl Future<Output = Result<Permission, HookFailed>> + Send {
        let action = match request {
            AdminRequest::Create { .. } => AdminAction::Create,
            AdminRequest::Change { change, .. } => change.action(),
            AdminRequest::Delete { .. } => AdminAction::Delete,
            AdminRequest::ReleaseName { .. } => AdminAction::ReleaseName,
            #[cfg(feature = "invitations")]
            AdminRequest::Invite { .. } => AdminAction::Invite,
        };
        self.0
            .admin_asked
            .lock()
            .expect("asked")
            .push((actor, action));
        let refused = self.0.refuse_admin.load(Ordering::SeqCst)
            || (matches!(
                request,
                AdminRequest::Change {
                    change: AdminChange::Rename(_),
                    ..
                }
            ) && self.0.refuse_rename.load(Ordering::SeqCst));
        let reads = self.0.admin_reads.load(Ordering::SeqCst);
        async move {
            if reads {
                txn.query_one_raw(Statement::from_string(
                    txn.get_database_backend(),
                    "SELECT COUNT(*) FROM aster_forge_auth_invitations",
                ))
                .await
                .map_err(|_| HookFailed { retryable: false })?;
            }
            Ok(if refused {
                Permission::Refused
            } else {
                Permission::Allowed
            })
        }
    }

    /// Refuses every new address while `refuse_address` is set.
    fn admits_new_address_in(
        &self,
        _txn: TransactionRef<'_>,
        _account: &Account,
        _address: &NormalizedEmail,
    ) -> impl Future<Output = Result<bool, HookFailed>> + Send {
        std::future::ready(Ok(!self.0.refuse_address.load(Ordering::SeqCst)))
    }

    /// Whether the account is in `email_codes`.
    #[cfg(feature = "mfa")]
    fn email_code_factor_in(
        &self,
        _txn: TransactionRef<'_>,
        account: &Account,
    ) -> impl Future<Output = Result<bool, HookFailed>> + Send {
        std::future::ready(Ok(self
            .0
            .email_codes
            .lock()
            .expect("email codes")
            .contains(&account.id())))
    }

    #[cfg(feature = "external")]
    /// Records the account a provider created, with the display name it reported.
    fn account_created_in(
        &self,
        _txn: TransactionRef<'_>,
        account: &Account,
        display_name: Option<&str>,
        _context: &&'static str,
    ) -> impl Future<Output = Result<(), HookFailed>> + Send {
        self.0
            .created
            .lock()
            .expect("created")
            .push((account.id(), display_name.map(str::to_owned)));
        std::future::ready(Ok(()))
    }

    /// Records the recovered account.
    fn account_recovered_in(
        &self,
        _txn: TransactionRef<'_>,
        account: &Account,
        credentials: ResetCredentials,
    ) -> impl Future<Output = Result<(), HookFailed>> + Send {
        self.0
            .recovered
            .lock()
            .expect("recovered")
            .push((account.id(), credentials));
        std::future::ready(Ok(()))
    }

    /// Records the account: the test product has no credentials of its own.
    fn remove_credentials_in(
        &self,
        _txn: TransactionRef<'_>,
        account: &Account,
    ) -> impl Future<Output = Result<(), HookFailed>> + Send {
        self.0
            .credentials_removed
            .lock()
            .expect("removed")
            .push(account.id());
        std::future::ready(Ok(()))
    }

    fn account_deleted_in(
        &self,
        _txn: TransactionRef<'_>,
        account: &Account,
    ) -> impl Future<Output = Result<(), HookFailed>> + Send {
        self.0.deleted.lock().expect("deleted").push(account.id());
        std::future::ready(if self.0.fail_deletion.load(Ordering::SeqCst) {
            Err(HookFailed { retryable: false })
        } else {
            Ok(())
        })
    }

    fn purge_effects(&self) -> Purged {
        Purged {
            hooks: self.clone(),
            ids: Vec::new(),
        }
    }

    /// Deletes up to `purge_batch` of the account's `product_content` rows, lowest id first, and
    /// answers `More` while any is left; a failing batch deletes its rows, then fails.
    async fn purge_deleted_in(
        &self,
        txn: TransactionRef<'_>,
        account: &DeletedAccount,
        effects: &mut Purged,
    ) -> Result<PurgeStep, HookFailed> {
        self.0.purge_calls.lock().expect("calls").push(account.id());
        let batch = self.0.purge_batch.load(Ordering::SeqCst);
        if batch == 0 {
            return Ok(PurgeStep::Done);
        }
        let failed = |_| HookFailed { retryable: false };
        let ids: Vec<i64> = txn
            .query_all_raw(Statement::from_string(
                txn.get_database_backend(),
                format!(
                    "SELECT id FROM product_content WHERE account_id = {} ORDER BY id LIMIT {batch}",
                    account.id().get()
                ),
            ))
            .await
            .map_err(failed)?
            .into_iter()
            .map(|row| row.try_get_by_index::<i64>(0).expect("id"))
            .collect();
        for id in &ids {
            txn.execute_sql(&format!("DELETE FROM product_content WHERE id = {id}"))
                .await
                .map_err(failed)?;
        }
        effects.ids.clone_from(&ids);
        for (left, retryable) in [
            (&self.0.fatal_purges, false),
            (&self.0.failing_purges, true),
        ] {
            let failures = left.load(Ordering::SeqCst);
            if failures > 0 {
                left.store(failures - 1, Ordering::SeqCst);
                return Err(HookFailed { retryable });
            }
        }
        let left = txn
            .query_one_raw(Statement::from_string(
                txn.get_database_backend(),
                format!(
                    "SELECT COUNT(*) FROM product_content WHERE account_id = {}",
                    account.id().get()
                ),
            ))
            .await
            .map_err(failed)?
            .expect("a row")
            .try_get_by_index::<i64>(0)
            .expect("count");
        Ok(if left > 0 {
            PurgeStep::More
        } else {
            PurgeStep::Done
        })
    }

    /// Removes nothing of its own (the test product has no rows); a kept account first writes to
    /// it, to show the rollback, and a failing one fails.
    async fn remove_unactivated_in(
        &self,
        txn: TransactionRef<'_>,
        account: &Account,
    ) -> Result<ExpiredRegistration, HookFailed> {
        if self
            .0
            .fail_removal
            .lock()
            .expect("fail")
            .contains(&account.id())
        {
            return Err(HookFailed { retryable: false });
        }
        if self.0.keep.lock().expect("keep").contains(&account.id()) {
            txn.execute_sql(&format!(
                "UPDATE {ACCOUNTS_TABLE} SET must_change_password = NOT must_change_password \
                     WHERE id = {}",
                account.id().get()
            ))
            .await
            .map_err(|_| HookFailed { retryable: false })?;
            return Ok(ExpiredRegistration::Keep);
        }
        self.0.removed.lock().expect("removed").push(account.id());
        Ok(ExpiredRegistration::Remove)
    }

    fn is_retryable(&self, error: &HookFailed) -> bool {
        error.retryable
    }
}

/// What one purge batch of the test product leaves for after its commit: the ids it deleted,
/// recorded with whether the batch committed.
pub(super) struct Purged {
    hooks: Hooks,
    ids: Vec<i64>,
}

impl TransactionEffects for Purged {
    async fn finish(self, outcome: TransactionOutcome) {
        self.hooks
            .0
            .purged
            .lock()
            .expect("purged")
            .push((self.ids, outcome.is_committed()));
    }
}
