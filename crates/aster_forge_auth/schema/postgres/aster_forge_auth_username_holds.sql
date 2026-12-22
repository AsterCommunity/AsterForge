-- Schema of aster_forge_auth_username_holds as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.auth.accounts/m20261208_000001_accounts (released)
-- entry com.astercosm.forge.auth.accounts/m20261209_000001_sessions (released)
-- entry com.astercosm.forge.auth.accounts/m20261209_000002_pending_sign_ins (released)
-- entry com.astercosm.forge.auth.accounts/m20261209_000003_username_holds (released)
-- entry com.astercosm.forge.auth.accounts/m20261210_000002_first_account (released)
-- entry com.astercosm.forge.auth.accounts/m20261212_000001_invitations (released)
-- released schema
column held_until timestamp with time zone NOT NULL
column username character varying(64) NOT NULL COLLATE "C"
constraint aster_forge_auth_username_holds_pkey PRIMARY KEY (username)
index CREATE INDEX idx_aster_forge_auth_username_holds_held_until ON public.aster_forge_auth_username_holds USING btree (held_until)
table r p 
-- current schema
column held_until timestamp with time zone NOT NULL
column username character varying(64) NOT NULL COLLATE "C"
constraint aster_forge_auth_username_holds_pkey PRIMARY KEY (username)
index CREATE INDEX idx_aster_forge_auth_username_holds_held_until ON public.aster_forge_auth_username_holds USING btree (held_until)
table r p 
