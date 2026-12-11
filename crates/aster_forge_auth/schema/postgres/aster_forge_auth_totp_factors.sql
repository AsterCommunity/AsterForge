-- Schema of aster_forge_auth_totp_factors as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.auth.mfa/m20261203_000001_totp_factors (released)
-- entry com.astercosm.forge.auth.mfa/m20261203_000002_recovery_codes (released)
-- released schema
column account_id bigint NOT NULL
column enabled_at timestamp with time zone
column last_used_step bigint
column pending_envelope character varying(512) COLLATE "C"
column pending_expires_at timestamp with time zone
column secret_envelope character varying(512) COLLATE "C"
column updated_at timestamp with time zone NOT NULL
constraint aster_forge_auth_totp_factors_pkey PRIMARY KEY (account_id)
constraint fk_aster_forge_auth_totp_factors_account_id FOREIGN KEY (account_id) REFERENCES aster_forge_auth_accounts(id) ON DELETE RESTRICT
table r p 
-- current schema
column account_id bigint NOT NULL
column enabled_at timestamp with time zone
column last_used_step bigint
column pending_envelope character varying(512) COLLATE "C"
column pending_expires_at timestamp with time zone
column secret_envelope character varying(512) COLLATE "C"
column updated_at timestamp with time zone NOT NULL
constraint aster_forge_auth_totp_factors_pkey PRIMARY KEY (account_id)
constraint fk_aster_forge_auth_totp_factors_account_id FOREIGN KEY (account_id) REFERENCES aster_forge_auth_accounts(id) ON DELETE RESTRICT
table r p 
