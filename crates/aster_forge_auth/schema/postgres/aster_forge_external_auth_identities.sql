-- Schema of aster_forge_external_auth_identities as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.external_auth/m20261203_000001_external_auth_identities (released)
-- entry com.astercosm.forge.external_auth/m20261203_000002_external_auth_login_flows (released)
-- entry com.astercosm.forge.external_auth/m20261203_000003_external_auth_pending_flows (released)
-- released schema
column account_id bigint NOT NULL
column created_at timestamp with time zone NOT NULL
column display_name_snapshot character varying(255)
column email_snapshot character varying(255)
column id bigint NOT NULL IDENTITY d
column identity_namespace character varying(512) NOT NULL COLLATE "C"
column last_login_at timestamp with time zone
column provider_id bigint NOT NULL
column subject character varying(255) NOT NULL COLLATE "C"
column updated_at timestamp with time zone NOT NULL
constraint aster_forge_external_auth_identities_pkey PRIMARY KEY (id)
constraint fk_aster_forge_external_auth_identities_account_id FOREIGN KEY (account_id) REFERENCES aster_forge_auth_accounts(id) ON DELETE RESTRICT
index CREATE INDEX idx_aster_forge_external_auth_identities_account_created_id ON public.aster_forge_external_auth_identities USING btree (account_id, created_at, id)
index CREATE UNIQUE INDEX idx_aster_forge_external_auth_identities_account_provider ON public.aster_forge_external_auth_identities USING btree (account_id, provider_id)
index CREATE UNIQUE INDEX idx_aster_forge_external_auth_identities_namespace_subject ON public.aster_forge_external_auth_identities USING btree (identity_namespace, subject)
index CREATE UNIQUE INDEX idx_aster_forge_external_auth_identities_provider_subject ON public.aster_forge_external_auth_identities USING btree (provider_id, subject)
sequence id bigint start 1 increment 1 min 1 max 9223372036854775807 cache 1
table r p 
-- current schema
column account_id bigint NOT NULL
column created_at timestamp with time zone NOT NULL
column display_name_snapshot character varying(255)
column email_snapshot character varying(255)
column id bigint NOT NULL IDENTITY d
column identity_namespace character varying(512) NOT NULL COLLATE "C"
column last_login_at timestamp with time zone
column provider_id bigint NOT NULL
column subject character varying(255) NOT NULL COLLATE "C"
column updated_at timestamp with time zone NOT NULL
constraint aster_forge_external_auth_identities_pkey PRIMARY KEY (id)
constraint fk_aster_forge_external_auth_identities_account_id FOREIGN KEY (account_id) REFERENCES aster_forge_auth_accounts(id) ON DELETE RESTRICT
index CREATE INDEX idx_aster_forge_external_auth_identities_account_created_id ON public.aster_forge_external_auth_identities USING btree (account_id, created_at, id)
index CREATE UNIQUE INDEX idx_aster_forge_external_auth_identities_account_provider ON public.aster_forge_external_auth_identities USING btree (account_id, provider_id)
index CREATE UNIQUE INDEX idx_aster_forge_external_auth_identities_namespace_subject ON public.aster_forge_external_auth_identities USING btree (identity_namespace, subject)
index CREATE UNIQUE INDEX idx_aster_forge_external_auth_identities_provider_subject ON public.aster_forge_external_auth_identities USING btree (provider_id, subject)
sequence id bigint start 1 increment 1 min 1 max 9223372036854775807 cache 1
table r p 
