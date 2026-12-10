-- Schema of aster_forge_external_auth_prepared_sign_ins as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.external_auth/m20261203_000001_external_auth_identities
-- entry com.astercosm.forge.external_auth/m20261203_000002_external_auth_login_flows
-- entry com.astercosm.forge.external_auth/m20261203_000003_external_auth_pending_flows
-- entry com.astercosm.forge.external_auth/m20261203_000004_external_auth_prepared_sign_ins
-- current schema
column account_id bigint NOT NULL
column external_id character varying(255) COLLATE "C"
column id_kind smallint
column identity_namespace character varying(512) NOT NULL COLLATE "C"
column method character varying(32) NOT NULL
column provider_id bigint
constraint aster_forge_external_auth_prepared_sign_ins_pkey PRIMARY KEY (account_id)
constraint fk_aster_forge_external_auth_prepared_sign_ins_account_id FOREIGN KEY (account_id) REFERENCES aster_forge_auth_accounts(id) ON DELETE RESTRICT
index CREATE UNIQUE INDEX idx_aster_forge_external_auth_prepared_sign_ins_external_id ON public.aster_forge_external_auth_prepared_sign_ins USING btree (id_kind, identity_namespace, external_id)
table r p 
