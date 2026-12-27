-- Schema of aster_forge_audit_logs as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.audit/m20261204_000001_audit_logs (released)
-- released schema
column action character varying(64) NOT NULL COLLATE "C"
column created_at timestamp with time zone NOT NULL
column details text
column entity_id bigint
column entity_name character varying(255)
column entity_type character varying(64) NOT NULL COLLATE "C"
column id bigint NOT NULL IDENTITY d
column idempotency_key character varying(191) NOT NULL COLLATE "C"
column ip_address character varying(128)
column request_digest bytea NOT NULL
column truncated character varying(255)
column user_agent character varying(512)
column user_id bigint NOT NULL DEFAULT 0
constraint aster_forge_audit_logs_pkey PRIMARY KEY (id)
index CREATE INDEX idx_aster_forge_audit_logs_action ON public.aster_forge_audit_logs USING btree (action)
index CREATE INDEX idx_aster_forge_audit_logs_action_created_id ON public.aster_forge_audit_logs USING btree (action, created_at, id)
index CREATE INDEX idx_aster_forge_audit_logs_action_created_user ON public.aster_forge_audit_logs USING btree (action, created_at, user_id)
index CREATE INDEX idx_aster_forge_audit_logs_created_at ON public.aster_forge_audit_logs USING btree (created_at)
index CREATE INDEX idx_aster_forge_audit_logs_created_id ON public.aster_forge_audit_logs USING btree (created_at, id)
index CREATE INDEX idx_aster_forge_audit_logs_entity_type_created_id ON public.aster_forge_audit_logs USING btree (entity_type, created_at, id)
index CREATE INDEX idx_aster_forge_audit_logs_user_created_id ON public.aster_forge_audit_logs USING btree (user_id, created_at, id)
index CREATE INDEX idx_aster_forge_audit_logs_user_id ON public.aster_forge_audit_logs USING btree (user_id)
index CREATE UNIQUE INDEX idx_aster_forge_audit_logs_idempotency_key ON public.aster_forge_audit_logs USING btree (idempotency_key)
sequence id bigint start 1 increment 1 min 1 max 9223372036854775807 cache 1
table r p 
-- current schema
column action character varying(64) NOT NULL COLLATE "C"
column created_at timestamp with time zone NOT NULL
column details text
column entity_id bigint
column entity_name character varying(255)
column entity_type character varying(64) NOT NULL COLLATE "C"
column id bigint NOT NULL IDENTITY d
column idempotency_key character varying(191) NOT NULL COLLATE "C"
column ip_address character varying(128)
column request_digest bytea NOT NULL
column truncated character varying(255)
column user_agent character varying(512)
column user_id bigint NOT NULL DEFAULT 0
constraint aster_forge_audit_logs_pkey PRIMARY KEY (id)
index CREATE INDEX idx_aster_forge_audit_logs_action ON public.aster_forge_audit_logs USING btree (action)
index CREATE INDEX idx_aster_forge_audit_logs_action_created_id ON public.aster_forge_audit_logs USING btree (action, created_at, id)
index CREATE INDEX idx_aster_forge_audit_logs_action_created_user ON public.aster_forge_audit_logs USING btree (action, created_at, user_id)
index CREATE INDEX idx_aster_forge_audit_logs_created_at ON public.aster_forge_audit_logs USING btree (created_at)
index CREATE INDEX idx_aster_forge_audit_logs_created_id ON public.aster_forge_audit_logs USING btree (created_at, id)
index CREATE INDEX idx_aster_forge_audit_logs_entity_type_created_id ON public.aster_forge_audit_logs USING btree (entity_type, created_at, id)
index CREATE INDEX idx_aster_forge_audit_logs_user_created_id ON public.aster_forge_audit_logs USING btree (user_id, created_at, id)
index CREATE INDEX idx_aster_forge_audit_logs_user_id ON public.aster_forge_audit_logs USING btree (user_id)
index CREATE UNIQUE INDEX idx_aster_forge_audit_logs_idempotency_key ON public.aster_forge_audit_logs USING btree (idempotency_key)
sequence id bigint start 1 increment 1 min 1 max 9223372036854775807 cache 1
table r p 
