-- Schema of aster_forge_auth_pending_sign_ins as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.auth.accounts/m20261208_000001_accounts (released)
-- entry com.astercosm.forge.auth.accounts/m20261209_000001_sessions (released)
-- entry com.astercosm.forge.auth.accounts/m20261209_000002_pending_sign_ins (released)
-- entry com.astercosm.forge.auth.accounts/m20261209_000003_username_holds (released)
-- entry com.astercosm.forge.auth.accounts/m20261210_000002_first_account (released)
-- entry com.astercosm.forge.auth.accounts/m20261212_000001_invitations (released)
-- released schema
column account_id bigint NOT NULL
column created_at timestamp with time zone NOT NULL
column expires_at timestamp with time zone NOT NULL
column id character varying(64) NOT NULL COLLATE "C"
column opened_by_reset boolean NOT NULL DEFAULT false
column session_version bigint NOT NULL
column token_hash character varying(64) NOT NULL COLLATE "C"
constraint aster_forge_auth_pending_sign_ins_pkey PRIMARY KEY (id)
constraint fk_aster_forge_auth_pending_sign_ins_account_id FOREIGN KEY (account_id) REFERENCES aster_forge_auth_accounts(id) ON DELETE RESTRICT
index CREATE INDEX idx_aster_forge_auth_pending_sign_ins_account ON public.aster_forge_auth_pending_sign_ins USING btree (account_id, created_at)
index CREATE INDEX idx_aster_forge_auth_pending_sign_ins_expiry ON public.aster_forge_auth_pending_sign_ins USING btree (expires_at)
index CREATE UNIQUE INDEX idx_aster_forge_auth_pending_sign_ins_token_hash ON public.aster_forge_auth_pending_sign_ins USING btree (token_hash)
table r p 
-- current schema
column account_id bigint NOT NULL
column created_at timestamp with time zone NOT NULL
column expires_at timestamp with time zone NOT NULL
column id character varying(64) NOT NULL COLLATE "C"
column opened_by_reset boolean NOT NULL DEFAULT false
column session_version bigint NOT NULL
column token_hash character varying(64) NOT NULL COLLATE "C"
constraint aster_forge_auth_pending_sign_ins_pkey PRIMARY KEY (id)
constraint fk_aster_forge_auth_pending_sign_ins_account_id FOREIGN KEY (account_id) REFERENCES aster_forge_auth_accounts(id) ON DELETE RESTRICT
index CREATE INDEX idx_aster_forge_auth_pending_sign_ins_account ON public.aster_forge_auth_pending_sign_ins USING btree (account_id, created_at)
index CREATE INDEX idx_aster_forge_auth_pending_sign_ins_expiry ON public.aster_forge_auth_pending_sign_ins USING btree (expires_at)
index CREATE UNIQUE INDEX idx_aster_forge_auth_pending_sign_ins_token_hash ON public.aster_forge_auth_pending_sign_ins USING btree (token_hash)
table r p 
