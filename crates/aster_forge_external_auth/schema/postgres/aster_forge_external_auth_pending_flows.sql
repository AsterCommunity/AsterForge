-- Schema of aster_forge_external_auth_pending_flows as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.external_auth/m20261203_000001_external_auth_identities
-- entry com.astercosm.forge.external_auth/m20261203_000002_external_auth_login_flows
-- entry com.astercosm.forge.external_auth/m20261203_000003_external_auth_pending_flows
-- current schema
column browser_binding_hash character varying(64) NOT NULL
column consumed_at timestamp with time zone
column created_at timestamp with time zone NOT NULL
column display_name character varying(255)
column expires_at timestamp with time zone NOT NULL
column flow_hash character varying(64) NOT NULL
column identity_namespace character varying(512) NOT NULL
column offer_account_id bigint
column offer_basis character varying(16)
column offer_email character varying(255)
column preferred_username character varying(255)
column provider_email character varying(255)
column provider_id bigint NOT NULL
column return_path character varying(2048) NOT NULL
column subject character varying(255) NOT NULL
constraint aster_forge_external_auth_pending_flows_pkey PRIMARY KEY (flow_hash)
index CREATE INDEX idx_aster_forge_external_auth_pending_flows_expires_at ON public.aster_forge_external_auth_pending_flows USING btree (expires_at)
index CREATE INDEX idx_aster_forge_external_auth_pending_flows_offer_account_id ON public.aster_forge_external_auth_pending_flows USING btree (offer_account_id)
table r p 
