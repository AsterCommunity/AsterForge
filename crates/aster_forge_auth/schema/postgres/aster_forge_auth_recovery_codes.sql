-- Schema of aster_forge_auth_recovery_codes as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.auth.mfa/m20261203_000001_totp_factors (released)
-- entry com.astercosm.forge.auth.mfa/m20261203_000002_recovery_codes (released)
-- released schema
column account_id bigint NOT NULL
column code_hash character varying(64) NOT NULL COLLATE "C"
column created_at timestamp with time zone NOT NULL
column id bigint NOT NULL IDENTITY d
column used_at timestamp with time zone
constraint aster_forge_auth_recovery_codes_pkey PRIMARY KEY (id)
constraint fk_aster_forge_auth_recovery_codes_account_id FOREIGN KEY (account_id) REFERENCES aster_forge_auth_accounts(id) ON DELETE RESTRICT
index CREATE UNIQUE INDEX idx_aster_forge_auth_recovery_codes_account_hash ON public.aster_forge_auth_recovery_codes USING btree (account_id, code_hash)
sequence id bigint start 1 increment 1 min 1 max 9223372036854775807 cache 1
table r p 
-- current schema
column account_id bigint NOT NULL
column code_hash character varying(64) NOT NULL COLLATE "C"
column created_at timestamp with time zone NOT NULL
column id bigint NOT NULL IDENTITY d
column used_at timestamp with time zone
constraint aster_forge_auth_recovery_codes_pkey PRIMARY KEY (id)
constraint fk_aster_forge_auth_recovery_codes_account_id FOREIGN KEY (account_id) REFERENCES aster_forge_auth_accounts(id) ON DELETE RESTRICT
index CREATE UNIQUE INDEX idx_aster_forge_auth_recovery_codes_account_hash ON public.aster_forge_auth_recovery_codes USING btree (account_id, code_hash)
sequence id bigint start 1 increment 1 min 1 max 9223372036854775807 cache 1
table r p 
