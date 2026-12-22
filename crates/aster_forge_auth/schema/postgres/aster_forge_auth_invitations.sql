-- Schema of aster_forge_auth_invitations as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.auth.accounts/m20261208_000001_accounts (released)
-- entry com.astercosm.forge.auth.accounts/m20261209_000001_sessions (released)
-- entry com.astercosm.forge.auth.accounts/m20261209_000002_pending_sign_ins (released)
-- entry com.astercosm.forge.auth.accounts/m20261209_000003_username_holds (released)
-- entry com.astercosm.forge.auth.accounts/m20261210_000002_first_account (released)
-- entry com.astercosm.forge.auth.accounts/m20261212_000001_invitations (released)
-- released schema
column accepted_account_id bigint
column email character varying(254) COLLATE "C"
column ended_at timestamp with time zone
column expires_at timestamp with time zone NOT NULL
column id bigint NOT NULL IDENTITY d
column issued_at timestamp with time zone NOT NULL
column issued_by bigint
column status character varying(16) NOT NULL COLLATE "C"
constraint aster_forge_auth_invitations_pkey PRIMARY KEY (id)
index CREATE INDEX idx_aster_forge_auth_invitations_email ON public.aster_forge_auth_invitations USING btree (email, status)
index CREATE INDEX idx_aster_forge_auth_invitations_issued ON public.aster_forge_auth_invitations USING btree (issued_at, id)
sequence id bigint start 1 increment 1 min 1 max 9223372036854775807 cache 1
table r p 
-- current schema
column accepted_account_id bigint
column email character varying(254) COLLATE "C"
column ended_at timestamp with time zone
column expires_at timestamp with time zone NOT NULL
column id bigint NOT NULL IDENTITY d
column issued_at timestamp with time zone NOT NULL
column issued_by bigint
column status character varying(16) NOT NULL COLLATE "C"
constraint aster_forge_auth_invitations_pkey PRIMARY KEY (id)
index CREATE INDEX idx_aster_forge_auth_invitations_email ON public.aster_forge_auth_invitations USING btree (email, status)
index CREATE INDEX idx_aster_forge_auth_invitations_issued ON public.aster_forge_auth_invitations USING btree (issued_at, id)
sequence id bigint start 1 increment 1 min 1 max 9223372036854775807 cache 1
table r p 
