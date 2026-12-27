//! The audit events of the account flows and the administrative actions they name.

/// Which administrative request (a creation, a change, a deletion, a name's release), for the
/// audit ([`AccountEvent::Administered`], [`AccountEvent::AdministrationRefused`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdminAction {
    /// The account's creation (`AccountFlows::create_account_in`).
    Create,
    /// `AdminChange::PasswordChange(PasswordChangeDue::Required)`.
    RequirePasswordChange,
    /// `AdminChange::PasswordChange(PasswordChangeDue::Waived)`.
    WaivePasswordChange,
    /// `AdminChange::TemporaryPassword`.
    TemporaryPassword,
    /// `AdminChange::Status` to active.
    Enable,
    /// `AdminChange::Status` to disabled.
    Disable,
    /// `AdminChange::EndSessions`.
    EndSessions,
    /// `AdminChange::Activate`.
    Activate,
    /// `AdminChange::Prove`.
    Prove,
    /// `AdminChange::Unprove`.
    Unprove,
    /// `AdminChange::RemoveSecondFactor`.
    RemoveSecondFactor,
    /// `AdminChange::Rename`.
    Rename,
    /// `AdminChange::Email`.
    Email,
    /// The account's deletion (`AccountFlows::delete_account_in`).
    Delete,
    /// The release of a deleted account's name (`AccountFlows::release_deleted_name_in`).
    ReleaseName,
    /// An invitation's issue (`AccountFlows::issue_invitation_in`). Only its refusal is audited:
    /// the issue itself is the invitation's row.
    #[cfg(feature = "invitations")]
    Invite,
}

impl AdminAction {
    /// A stable `snake_case` name for logs, metrics labels and audit actions.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Create => "admin_created",
            Self::RequirePasswordChange => "admin_password_change_required",
            Self::WaivePasswordChange => "admin_password_change_waived",
            Self::TemporaryPassword => "admin_temporary_password_set",
            Self::Enable => "admin_enabled",
            Self::Disable => "admin_disabled",
            Self::EndSessions => "admin_sessions_ended",
            Self::Activate => "admin_activated",
            Self::Prove => "admin_email_proven",
            Self::Unprove => "admin_email_unproven",
            Self::RemoveSecondFactor => "admin_second_factor_removed",
            Self::Rename => "admin_renamed",
            Self::Email => "admin_email_changed",
            Self::Delete => "admin_deleted",
            Self::ReleaseName => "admin_name_released",
            #[cfg(feature = "invitations")]
            Self::Invite => "admin_invited",
        }
    }

    /// The name of its refusal ([`AccountEvent::AdministrationRefused`]).
    #[must_use]
    pub const fn refused_as_str(self) -> &'static str {
        match self {
            Self::Create => "admin_created_refused",
            Self::RequirePasswordChange => "admin_password_change_required_refused",
            Self::WaivePasswordChange => "admin_password_change_waived_refused",
            Self::TemporaryPassword => "admin_temporary_password_set_refused",
            Self::Enable => "admin_enabled_refused",
            Self::Disable => "admin_disabled_refused",
            Self::EndSessions => "admin_sessions_ended_refused",
            Self::Activate => "admin_activated_refused",
            Self::Prove => "admin_email_proven_refused",
            Self::Unprove => "admin_email_unproven_refused",
            Self::RemoveSecondFactor => "admin_second_factor_removed_refused",
            Self::Rename => "admin_renamed_refused",
            Self::Email => "admin_email_changed_refused",
            Self::Delete => "admin_deleted_refused",
            Self::ReleaseName => "admin_name_released_refused",
            #[cfg(feature = "invitations")]
            Self::Invite => "admin_invited_refused",
        }
    }

    /// Every action, for exhaustive lists (metrics labels, a product's audit filter).
    pub const ALL: &'static [Self] = &[
        Self::Create,
        Self::RequirePasswordChange,
        Self::WaivePasswordChange,
        Self::TemporaryPassword,
        Self::Enable,
        Self::Disable,
        Self::EndSessions,
        Self::Activate,
        Self::Prove,
        Self::Unprove,
        Self::RemoveSecondFactor,
        Self::Rename,
        Self::Email,
        Self::Delete,
        Self::ReleaseName,
        #[cfg(feature = "invitations")]
        Self::Invite,
    ];
}

/// What `AccountHooks::flow_audit` composes an audit entry of. Exhaustive, as `MailFlow` is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountEvent {
    /// A password reset link was mailed.
    ResetMailed,
    /// An activation link was mailed.
    ActivationMailed,
    /// The owner of an address was told someone tried to register with it.
    AddressTakenNoticed,
    /// An account awaiting activation was activated: its address is proven.
    Activated,
    /// An activation link was tried with a wrong password (bounded by the sign-in backoff).
    ActivationFailed,
    /// A live activation link was refused (the account is no longer awaiting activation, is
    /// disabled, has another address now, or the product does not admit it).
    ActivationRefused,
    /// The password was reset by a mailed link: the address is proven, the session version
    /// moved, and the access review is due.
    PasswordReset,
    /// A reset removed what gave access without a sign-in (the address was neither proven nor
    /// assumed): the
    /// product's `AccountHooks::remove_credentials_in` ran. Written with
    /// [`Self::PasswordReset`].
    CredentialsRemoved,
    /// A reset link found live before the lock was refused under it (the account is disabled,
    /// has another address now, is past its registration window, has no profile, the product
    /// does not admit it, or password sign-in is off). The link is not
    /// checked again before the refusal: it may have been spent or expired meanwhile.
    ResetRefused,
    /// The account changed its own password in one of its sessions
    /// (`AccountFlows::change_password`): every other
    /// session and the reset links ended. The owner acted: `FlowAudit::actor` is `None`, as for
    /// every event the owner causes, and the audit's account is who.
    PasswordChanged,
    /// The access review a password reset made due ended. Either the account's owner finished
    /// it (`AccountFlows::finish_access_review`): the session it was finished in goes on at a new
    /// session version, restricted only by a password change still due, and every other session
    /// ended; the owner acted, so `FlowAudit::actor` is `None`. Or an administrator set a
    /// temporary password (`AdminChange::TemporaryPassword`) or required a password change
    /// (`AdminChange::PasswordChange(PasswordChangeDue::Required)`), audited beside it: every
    /// session ended, and `FlowAudit::actor` is the administrator.
    AccessReviewFinished,
    /// An email change was asked for
    /// (`AccountFlows::request_email_change`): the
    /// link went to the new address, or the notice to its owner, or nothing (that address's
    /// allowance used up). One event for all three, as the answer is.
    EmailChangeRequested,
    /// A pending email change was cancelled by its account.
    EmailChangeCancelled,
    /// The account's address changed by its owner's confirmation: the new address is proven.
    EmailChanged,
    /// The owner confirmed an email change to the account's own address: the address did not
    /// change, and its mailbox proved it (#865). No notice goes out.
    ProvenByEmailChange,
    /// An external provider created the account (the external sign-in, `crate::external`),
    /// without a password: proven when the provider is authoritative for the address, else
    /// assumed.
    #[cfg(feature = "external")]
    CreatedThroughProvider,
    /// A sign-in through a provider authoritative for the account's address, reporting it in this
    /// sign-in's claims, proved it.
    #[cfg(feature = "external")]
    ProvenThroughProvider,
    /// An external provider's identity was linked to the account, on the link page after a recent
    /// sign-in (the external sign-in, `crate::external`): a new way to sign in, noticed by mail
    /// and named by [`FlowAudit::identity`](crate::flows::FlowAudit::identity).
    #[cfg(feature = "external")]
    IdentityLinked,
    /// An external provider's identity was unlinked from the account
    /// (`ExternalFlows::unlink_in`): a way to sign in removed by its owner, no mail and named by
    /// [`FlowAudit::identity`](crate::flows::FlowAudit::identity).
    #[cfg(feature = "external")]
    IdentityUnlinked,
    /// An invitation was accepted (`AccountFlows::accept_invitation_in`): the account was
    /// created with the invited address, proven by the mailbox the invitation went to.
    #[cfg(feature = "invitations")]
    CreatedThroughInvitation,
    /// A sign-in's email code was mailed
    /// (`AccountFlows::send_email_code_in`).
    #[cfg(feature = "mfa")]
    EmailCodeSent,
    /// A sign-in's email code, mailed to the account's assumed address, passed the second-factor
    /// step (`MfaStore::second_factor_in`): the code reached that mailbox, so the address is
    /// proven. Not written when the address was proven already.
    #[cfg(feature = "mfa")]
    ProvenByEmailCode,
    /// An email change's link was refused under the lock (the account has another address or
    /// change pending now, or the new address was taken meanwhile).
    EmailChangeRefused,
    /// An administrator, or the server's command line, created the account
    /// (`AccountFlows::create_account_in`), changed it (`AccountFlows::administer_in`), deleted it
    /// or released its name; `FlowAudit::actor` is who (`None` for the command line).
    Administered(AdminAction),
    /// An administrative change was refused: the product's
    /// `AccountHooks::may_administer_in` declined it, or the account takes no such change
    /// (a temporary password for a disabled account). Nothing else was written.
    AdministrationRefused(AdminAction),
}

impl AccountEvent {
    /// A stable `snake_case` name for logs and metrics labels.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ResetMailed => "reset_mailed",
            Self::ActivationMailed => "activation_mailed",
            Self::AddressTakenNoticed => "address_taken_noticed",
            Self::Activated => "activated",
            Self::ActivationFailed => "activation_failed",
            Self::ActivationRefused => "activation_refused",
            Self::PasswordReset => "password_reset",
            Self::CredentialsRemoved => "credentials_removed",
            Self::ResetRefused => "reset_refused",
            Self::PasswordChanged => "password_changed",
            Self::AccessReviewFinished => "access_review_finished",
            Self::EmailChangeRequested => "email_change_requested",
            Self::EmailChangeCancelled => "email_change_cancelled",
            Self::EmailChanged => "email_changed",
            Self::ProvenByEmailChange => "proven_by_email_change",
            Self::EmailChangeRefused => "email_change_refused",
            #[cfg(feature = "mfa")]
            Self::EmailCodeSent => "email_code_sent",
            #[cfg(feature = "mfa")]
            Self::ProvenByEmailCode => "proven_by_email_code",
            #[cfg(feature = "external")]
            Self::CreatedThroughProvider => "created_through_provider",
            #[cfg(feature = "external")]
            Self::ProvenThroughProvider => "proven_through_provider",
            #[cfg(feature = "external")]
            Self::IdentityLinked => "identity_linked",
            #[cfg(feature = "external")]
            Self::IdentityUnlinked => "identity_unlinked",
            #[cfg(feature = "invitations")]
            Self::CreatedThroughInvitation => "created_through_invitation",
            Self::Administered(action) => action.as_str(),
            Self::AdministrationRefused(action) => action.refused_as_str(),
        }
    }
}
