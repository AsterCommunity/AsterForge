-- Schema of aster_forge_auth_pending_sign_ins as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.auth.accounts/m20261208_000001_accounts
-- entry com.astercosm.forge.auth.accounts/m20261209_000001_sessions
-- entry com.astercosm.forge.auth.accounts/m20261209_000002_pending_sign_ins
-- entry com.astercosm.forge.auth.accounts/m20261209_000003_username_holds
-- entry com.astercosm.forge.auth.accounts/m20261210_000001_registration_expiry
-- entry com.astercosm.forge.auth.accounts/m20261210_000002_first_account
-- entry com.astercosm.forge.auth.accounts/m20261211_000001_access_review
-- current schema
column account_id bigint NOT NULL
column created_at timestamp with time zone NOT NULL
column expires_at timestamp with time zone NOT NULL
column id character varying(64) NOT NULL COLLATE "C"
column session_version bigint NOT NULL
column token_hash character varying(64) NOT NULL COLLATE "C"
constraint aster_forge_auth_pending_sign_ins_pkey PRIMARY KEY (id)
constraint fk_aster_forge_auth_pending_sign_ins_account_id FOREIGN KEY (account_id) REFERENCES aster_forge_auth_accounts(id) ON DELETE RESTRICT
index CREATE INDEX idx_aster_forge_auth_pending_sign_ins_account ON public.aster_forge_auth_pending_sign_ins USING btree (account_id, created_at)
index CREATE INDEX idx_aster_forge_auth_pending_sign_ins_expiry ON public.aster_forge_auth_pending_sign_ins USING btree (expires_at)
index CREATE UNIQUE INDEX idx_aster_forge_auth_pending_sign_ins_token_hash ON public.aster_forge_auth_pending_sign_ins USING btree (token_hash)
table r p 
