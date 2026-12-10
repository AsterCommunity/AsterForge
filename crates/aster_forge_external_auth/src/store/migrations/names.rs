//! The schema names of the external auth tables the frozen entries use. The entities carry the
//! same names as literals; a test pins them to these.

/// Linked external identities.
pub(crate) mod identities {
    /// Table name.
    pub(crate) const TABLE: &str = "aster_forge_external_auth_identities";
    /// Stable row id column.
    pub(crate) const ID: &str = "id";
    /// Account id column (a key to the account table).
    pub(crate) const ACCOUNT_ID: &str = "account_id";
    /// The identity's key to the account table.
    pub(crate) const ACCOUNT_KEY: &str = "fk_aster_forge_external_auth_identities_account_id";
    /// Product provider row id column.
    pub(crate) const PROVIDER_ID: &str = "provider_id";
    /// Identity namespace column.
    pub(crate) const IDENTITY_NAMESPACE: &str = "identity_namespace";
    /// Subject column.
    pub(crate) const SUBJECT: &str = "subject";
    /// Email snapshot column.
    pub(crate) const EMAIL_SNAPSHOT: &str = "email_snapshot";
    /// Display name snapshot column.
    pub(crate) const DISPLAY_NAME_SNAPSHOT: &str = "display_name_snapshot";
    /// Link time column.
    pub(crate) const CREATED_AT: &str = "created_at";
    /// Last change column.
    pub(crate) const UPDATED_AT: &str = "updated_at";
    /// Last sign-in column.
    pub(crate) const LAST_LOGIN_AT: &str = "last_login_at";
    /// Every column, in table order.
    #[cfg(test)]
    pub(crate) const COLUMNS: &[&str] = &[
        ID,
        ACCOUNT_ID,
        PROVIDER_ID,
        IDENTITY_NAMESPACE,
        SUBJECT,
        EMAIL_SNAPSHOT,
        DISPLAY_NAME_SNAPSHOT,
        CREATED_AT,
        UPDATED_AT,
        LAST_LOGIN_AT,
    ];
    /// Unique index: the identity key.
    pub(crate) const NAMESPACE_SUBJECT_INDEX: &str =
        "idx_aster_forge_external_auth_identities_namespace_subject";
    /// Unique index: a provider's subject.
    pub(crate) const PROVIDER_SUBJECT_INDEX: &str =
        "idx_aster_forge_external_auth_identities_provider_subject";
    /// Unique index: one identity per provider and account.
    pub(crate) const ACCOUNT_PROVIDER_INDEX: &str =
        "idx_aster_forge_external_auth_identities_account_provider";
    /// Index for an account's identities in link order.
    pub(crate) const ACCOUNT_CREATED_ID_INDEX: &str =
        "idx_aster_forge_external_auth_identities_account_created_id";
}

/// Started sign-ins.
pub(crate) mod login_flows {
    /// Table name.
    pub(crate) const TABLE: &str = "aster_forge_external_auth_login_flows";
    /// `state` hash column, the primary key.
    pub(crate) const STATE_HASH: &str = "state_hash";
    /// Browser binding hash column.
    pub(crate) const BROWSER_BINDING_HASH: &str = "browser_binding_hash";
    /// Product provider row id column.
    pub(crate) const PROVIDER_ID: &str = "provider_id";
    /// Nonce column.
    pub(crate) const NONCE: &str = "nonce";
    /// PKCE verifier column.
    pub(crate) const PKCE_VERIFIER: &str = "pkce_verifier";
    /// Redirect URI column.
    pub(crate) const REDIRECT_URI: &str = "redirect_uri";
    /// Return path column.
    pub(crate) const RETURN_PATH: &str = "return_path";
    /// Start time column.
    pub(crate) const CREATED_AT: &str = "created_at";
    /// Expiry column.
    pub(crate) const EXPIRES_AT: &str = "expires_at";
    /// Consumption time column.
    pub(crate) const CONSUMED_AT: &str = "consumed_at";
    /// Every column, in table order.
    #[cfg(test)]
    pub(crate) const COLUMNS: &[&str] = &[
        STATE_HASH,
        BROWSER_BINDING_HASH,
        PROVIDER_ID,
        NONCE,
        PKCE_VERIFIER,
        REDIRECT_URI,
        RETURN_PATH,
        CREATED_AT,
        EXPIRES_AT,
        CONSUMED_AT,
    ];
    /// Index for expiry cleanup.
    pub(crate) const EXPIRES_AT_INDEX: &str =
        "idx_aster_forge_external_auth_login_flows_expires_at";
}

/// Pending sign-ins.
pub(crate) mod pending_flows {
    /// Table name.
    pub(crate) const TABLE: &str = "aster_forge_external_auth_pending_flows";
    /// Flow token hash column, the primary key.
    pub(crate) const FLOW_HASH: &str = "flow_hash";
    /// Browser binding hash column.
    pub(crate) const BROWSER_BINDING_HASH: &str = "browser_binding_hash";
    /// Product provider row id column.
    pub(crate) const PROVIDER_ID: &str = "provider_id";
    /// Identity namespace column.
    pub(crate) const IDENTITY_NAMESPACE: &str = "identity_namespace";
    /// Subject column.
    pub(crate) const SUBJECT: &str = "subject";
    /// Provider-asserted email column.
    pub(crate) const PROVIDER_EMAIL: &str = "provider_email";
    /// Display name column.
    pub(crate) const DISPLAY_NAME: &str = "display_name";
    /// Preferred username column.
    pub(crate) const PREFERRED_USERNAME: &str = "preferred_username";
    /// Claim id kind column (a small integer).
    pub(crate) const CLAIM_ID_KIND: &str = "claim_id_kind";
    /// Claim id issuer column.
    pub(crate) const CLAIM_ISSUER: &str = "claim_issuer";
    /// Claim id column.
    pub(crate) const CLAIM_EXTERNAL_ID: &str = "claim_external_id";
    /// Return path column.
    pub(crate) const RETURN_PATH: &str = "return_path";
    /// Creation time column.
    pub(crate) const CREATED_AT: &str = "created_at";
    /// Expiry column.
    pub(crate) const EXPIRES_AT: &str = "expires_at";
    /// Consumption time column.
    pub(crate) const CONSUMED_AT: &str = "consumed_at";
    /// Every column, in table order.
    #[cfg(test)]
    pub(crate) const COLUMNS: &[&str] = &[
        FLOW_HASH,
        BROWSER_BINDING_HASH,
        PROVIDER_ID,
        IDENTITY_NAMESPACE,
        SUBJECT,
        PROVIDER_EMAIL,
        DISPLAY_NAME,
        PREFERRED_USERNAME,
        CLAIM_ID_KIND,
        CLAIM_ISSUER,
        CLAIM_EXTERNAL_ID,
        RETURN_PATH,
        CREATED_AT,
        EXPIRES_AT,
        CONSUMED_AT,
    ];
    /// Index for expiry cleanup.
    pub(crate) const EXPIRES_AT_INDEX: &str =
        "idx_aster_forge_external_auth_pending_flows_expires_at";
}

/// Accounts prepared in advance, waiting for their claim (K9).
pub(crate) mod prepared_sign_ins {
    /// Table name.
    pub(crate) const TABLE: &str = "aster_forge_external_auth_prepared_sign_ins";
    /// Account id column, the key (and a key to the account table).
    pub(crate) const ACCOUNT_ID: &str = "account_id";
    /// The prepared sign-in's key to the account table.
    pub(crate) const ACCOUNT_KEY: &str =
        "fk_aster_forge_external_auth_prepared_sign_ins_account_id";
    /// Claim method column.
    pub(crate) const METHOD: &str = "method";
    /// Provider column (the authoritative-email method's provider).
    pub(crate) const PROVIDER_ID: &str = "provider_id";
    /// Id kind column (the external-id method's).
    pub(crate) const ID_KIND: &str = "id_kind";
    /// Issuer column (both methods).
    pub(crate) const IDENTITY_NAMESPACE: &str = "identity_namespace";
    /// External id column (the external-id method's).
    pub(crate) const EXTERNAL_ID: &str = "external_id";
    /// Every column, in table order.
    #[cfg(test)]
    pub(crate) const COLUMNS: &[&str] = &[
        ACCOUNT_ID,
        METHOD,
        PROVIDER_ID,
        ID_KIND,
        IDENTITY_NAMESPACE,
        EXTERNAL_ID,
    ];
    /// Unique index: one prepared account per external id. On `MySQL` it takes 2 + (512 + 255) ×
    /// 4 = 3070 of the 3072 bytes an index key may have: never widen `identity_namespace` or
    /// `external_id`, nor make `id_kind` wider than a small integer.
    pub(crate) const EXTERNAL_ID_INDEX: &str =
        "idx_aster_forge_external_auth_prepared_sign_ins_external_id";
}
