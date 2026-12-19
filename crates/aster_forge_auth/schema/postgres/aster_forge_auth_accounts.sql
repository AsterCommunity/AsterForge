-- Schema of aster_forge_auth_accounts as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.auth.accounts/m20261208_000001_accounts (released)
-- entry com.astercosm.forge.auth.accounts/m20261209_000001_sessions (released)
-- entry com.astercosm.forge.auth.accounts/m20261209_000002_pending_sign_ins (released)
-- entry com.astercosm.forge.auth.accounts/m20261209_000003_username_holds (released)
-- entry com.astercosm.forge.auth.accounts/m20261210_000002_first_account (released)
-- entry com.astercosm.forge.auth.accounts/m20261212_000001_invitations (released)
-- released schema
column access_review_due boolean NOT NULL DEFAULT false
column created_at timestamp with time zone NOT NULL
column deleted_at timestamp with time zone
column email character varying(254) COLLATE "C"
column email_proven_at timestamp with time zone
column email_standing character varying(32) COLLATE "C"
column id bigint NOT NULL IDENTITY d
column must_change_password boolean NOT NULL
column password_hash character varying(255) COLLATE "C"
column pending_email character varying(254) COLLATE "C"
column public_id character varying(36) NOT NULL COLLATE "C"
column purged_at timestamp with time zone
column registration_expires_at timestamp with time zone
column session_version bigint NOT NULL
column status character varying(16) NOT NULL COLLATE "C"
column updated_at timestamp with time zone NOT NULL
column username character varying(64) NOT NULL COLLATE "C"
constraint aster_forge_auth_accounts_pkey PRIMARY KEY (id)
index CREATE INDEX idx_aster_forge_auth_accounts_created ON public.aster_forge_auth_accounts USING btree (deleted_at, created_at, id)
index CREATE INDEX idx_aster_forge_auth_accounts_status ON public.aster_forge_auth_accounts USING btree (deleted_at, status, created_at, id)
index CREATE UNIQUE INDEX idx_aster_forge_auth_accounts_email ON public.aster_forge_auth_accounts USING btree (email)
index CREATE UNIQUE INDEX idx_aster_forge_auth_accounts_public_id ON public.aster_forge_auth_accounts USING btree (public_id)
index CREATE UNIQUE INDEX idx_aster_forge_auth_accounts_username ON public.aster_forge_auth_accounts USING btree (username)
sequence id bigint start 1 increment 1 min 1 max 9223372036854775807 cache 1
table r p 
-- current schema
column access_review_due boolean NOT NULL DEFAULT false
column created_at timestamp with time zone NOT NULL
column deleted_at timestamp with time zone
column email character varying(254) COLLATE "C"
column email_proven_at timestamp with time zone
column email_standing character varying(32) COLLATE "C"
column id bigint NOT NULL IDENTITY d
column must_change_password boolean NOT NULL
column password_hash character varying(255) COLLATE "C"
column pending_email character varying(254) COLLATE "C"
column public_id character varying(36) NOT NULL COLLATE "C"
column purged_at timestamp with time zone
column registration_expires_at timestamp with time zone
column session_version bigint NOT NULL
column status character varying(16) NOT NULL COLLATE "C"
column updated_at timestamp with time zone NOT NULL
column username character varying(64) NOT NULL COLLATE "C"
constraint aster_forge_auth_accounts_pkey PRIMARY KEY (id)
index CREATE INDEX idx_aster_forge_auth_accounts_created ON public.aster_forge_auth_accounts USING btree (deleted_at, created_at, id)
index CREATE INDEX idx_aster_forge_auth_accounts_status ON public.aster_forge_auth_accounts USING btree (deleted_at, status, created_at, id)
index CREATE UNIQUE INDEX idx_aster_forge_auth_accounts_email ON public.aster_forge_auth_accounts USING btree (email)
index CREATE UNIQUE INDEX idx_aster_forge_auth_accounts_public_id ON public.aster_forge_auth_accounts USING btree (public_id)
index CREATE UNIQUE INDEX idx_aster_forge_auth_accounts_username ON public.aster_forge_auth_accounts USING btree (username)
sequence id bigint start 1 increment 1 min 1 max 9223372036854775807 cache 1
table r p 
