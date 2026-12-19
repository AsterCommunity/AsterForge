-- Schema of aster_forge_auth_sessions as test_support::capture_schema reports it, after the entries below.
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
column current_access_expires_at timestamp with time zone
column current_issued_at timestamp with time zone
column current_refresh_jti character varying(128) COLLATE "C"
column id character varying(64) NOT NULL COLLATE "C"
column kind character varying(16) NOT NULL COLLATE "C"
column opened_by_reset boolean NOT NULL DEFAULT false
column previous_refresh_jti character varying(128) COLLATE "C"
column refresh_expires_at timestamp with time zone NOT NULL
column restriction character varying(32) NOT NULL COLLATE "C"
column revoked_at timestamp with time zone
column rotated_at timestamp with time zone
column session_version bigint NOT NULL
column signed_in_at timestamp with time zone NOT NULL
column token_hash character varying(64) COLLATE "C"
constraint aster_forge_auth_sessions_pkey PRIMARY KEY (id)
constraint ck_aster_forge_auth_sessions_kind CHECK (kind::text = 'browser'::text AND token_hash IS NULL AND current_refresh_jti IS NOT NULL AND current_issued_at IS NOT NULL AND current_access_expires_at IS NOT NULL OR kind::text = 'bearer'::text AND token_hash IS NOT NULL AND current_refresh_jti IS NULL AND current_issued_at IS NULL AND current_access_expires_at IS NULL AND previous_refresh_jti IS NULL AND restriction::text = 'none'::text AND opened_by_reset = false)
constraint fk_aster_forge_auth_sessions_account_id FOREIGN KEY (account_id) REFERENCES aster_forge_auth_accounts(id) ON DELETE RESTRICT
index CREATE INDEX idx_aster_forge_auth_sessions_account ON public.aster_forge_auth_sessions USING btree (account_id, revoked_at)
index CREATE INDEX idx_aster_forge_auth_sessions_expiry ON public.aster_forge_auth_sessions USING btree (refresh_expires_at)
index CREATE UNIQUE INDEX idx_aster_forge_auth_sessions_token_hash ON public.aster_forge_auth_sessions USING btree (token_hash)
table r p 
-- current schema
column account_id bigint NOT NULL
column created_at timestamp with time zone NOT NULL
column current_access_expires_at timestamp with time zone
column current_issued_at timestamp with time zone
column current_refresh_jti character varying(128) COLLATE "C"
column id character varying(64) NOT NULL COLLATE "C"
column kind character varying(16) NOT NULL COLLATE "C"
column opened_by_reset boolean NOT NULL DEFAULT false
column previous_refresh_jti character varying(128) COLLATE "C"
column refresh_expires_at timestamp with time zone NOT NULL
column restriction character varying(32) NOT NULL COLLATE "C"
column revoked_at timestamp with time zone
column rotated_at timestamp with time zone
column session_version bigint NOT NULL
column signed_in_at timestamp with time zone NOT NULL
column token_hash character varying(64) COLLATE "C"
constraint aster_forge_auth_sessions_pkey PRIMARY KEY (id)
constraint ck_aster_forge_auth_sessions_kind CHECK (kind::text = 'browser'::text AND token_hash IS NULL AND current_refresh_jti IS NOT NULL AND current_issued_at IS NOT NULL AND current_access_expires_at IS NOT NULL OR kind::text = 'bearer'::text AND token_hash IS NOT NULL AND current_refresh_jti IS NULL AND current_issued_at IS NULL AND current_access_expires_at IS NULL AND previous_refresh_jti IS NULL AND restriction::text = 'none'::text AND opened_by_reset = false)
constraint fk_aster_forge_auth_sessions_account_id FOREIGN KEY (account_id) REFERENCES aster_forge_auth_accounts(id) ON DELETE RESTRICT
index CREATE INDEX idx_aster_forge_auth_sessions_account ON public.aster_forge_auth_sessions USING btree (account_id, revoked_at)
index CREATE INDEX idx_aster_forge_auth_sessions_expiry ON public.aster_forge_auth_sessions USING btree (refresh_expires_at)
index CREATE UNIQUE INDEX idx_aster_forge_auth_sessions_token_hash ON public.aster_forge_auth_sessions USING btree (token_hash)
table r p 
