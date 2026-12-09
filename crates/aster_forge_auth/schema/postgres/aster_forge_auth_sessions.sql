-- Schema of aster_forge_auth_sessions as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.auth.accounts/m20261208_000001_accounts
-- entry com.astercosm.forge.auth.accounts/m20261209_000001_sessions
-- current schema
column account_id bigint NOT NULL
column created_at timestamp with time zone NOT NULL
column current_access_expires_at timestamp with time zone NOT NULL
column current_issued_at timestamp with time zone NOT NULL
column current_refresh_jti character varying(128) NOT NULL COLLATE "C"
column id character varying(64) NOT NULL COLLATE "C"
column previous_refresh_jti character varying(128) COLLATE "C"
column refresh_expires_at timestamp with time zone NOT NULL
column restriction character varying(32) NOT NULL COLLATE "C"
column revoked_at timestamp with time zone
column rotated_at timestamp with time zone
column session_version bigint NOT NULL
column signed_in_at timestamp with time zone NOT NULL
constraint aster_forge_auth_sessions_pkey PRIMARY KEY (id)
constraint fk_aster_forge_auth_sessions_account_id FOREIGN KEY (account_id) REFERENCES aster_forge_auth_accounts(id) ON DELETE RESTRICT
index CREATE INDEX idx_aster_forge_auth_sessions_account ON public.aster_forge_auth_sessions USING btree (account_id, revoked_at)
index CREATE INDEX idx_aster_forge_auth_sessions_expiry ON public.aster_forge_auth_sessions USING btree (refresh_expires_at)
table r p 
