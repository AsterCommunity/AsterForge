-- Schema of aster_forge_mail_outbox as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.mail/m20261204_000001_mail_outbox (released)
-- released schema
column attempt_count integer NOT NULL DEFAULT 0
column claim_stale_at timestamp with time zone
column claimed_by character varying(40) COLLATE "C"
column created_at timestamp with time zone NOT NULL
column id bigint NOT NULL IDENTITY d
column idempotency_key character varying(191) NOT NULL COLLATE "C"
column last_error text
column next_attempt_at timestamp with time zone NOT NULL
column payload_json text NOT NULL
column processing_started_at timestamp with time zone
column request_digest bytea NOT NULL
column sent_at timestamp with time zone
column state_version bigint NOT NULL DEFAULT 0
column status character varying(16) NOT NULL COLLATE "C"
column supersede_key bytea
column template_code character varying(64) NOT NULL
column to_address character varying(255) NOT NULL
column to_name character varying(255)
column updated_at timestamp with time zone NOT NULL
constraint aster_forge_mail_outbox_pkey PRIMARY KEY (id)
index CREATE INDEX idx_aster_forge_mail_outbox_due ON public.aster_forge_mail_outbox USING btree (status, next_attempt_at, created_at)
index CREATE INDEX idx_aster_forge_mail_outbox_processing ON public.aster_forge_mail_outbox USING btree (status, claim_stale_at, created_at)
index CREATE INDEX idx_aster_forge_mail_outbox_sent_at ON public.aster_forge_mail_outbox USING btree (sent_at)
index CREATE INDEX idx_aster_forge_mail_outbox_supersede ON public.aster_forge_mail_outbox USING btree (supersede_key, status)
index CREATE UNIQUE INDEX idx_aster_forge_mail_outbox_idempotency_key ON public.aster_forge_mail_outbox USING btree (idempotency_key)
sequence id bigint start 1 increment 1 min 1 max 9223372036854775807 cache 1
table r p 
-- current schema
column attempt_count integer NOT NULL DEFAULT 0
column claim_stale_at timestamp with time zone
column claimed_by character varying(40) COLLATE "C"
column created_at timestamp with time zone NOT NULL
column id bigint NOT NULL IDENTITY d
column idempotency_key character varying(191) NOT NULL COLLATE "C"
column last_error text
column next_attempt_at timestamp with time zone NOT NULL
column payload_json text NOT NULL
column processing_started_at timestamp with time zone
column request_digest bytea NOT NULL
column sent_at timestamp with time zone
column state_version bigint NOT NULL DEFAULT 0
column status character varying(16) NOT NULL COLLATE "C"
column supersede_key bytea
column template_code character varying(64) NOT NULL
column to_address character varying(255) NOT NULL
column to_name character varying(255)
column updated_at timestamp with time zone NOT NULL
constraint aster_forge_mail_outbox_pkey PRIMARY KEY (id)
index CREATE INDEX idx_aster_forge_mail_outbox_due ON public.aster_forge_mail_outbox USING btree (status, next_attempt_at, created_at)
index CREATE INDEX idx_aster_forge_mail_outbox_processing ON public.aster_forge_mail_outbox USING btree (status, claim_stale_at, created_at)
index CREATE INDEX idx_aster_forge_mail_outbox_sent_at ON public.aster_forge_mail_outbox USING btree (sent_at)
index CREATE INDEX idx_aster_forge_mail_outbox_supersede ON public.aster_forge_mail_outbox USING btree (supersede_key, status)
index CREATE UNIQUE INDEX idx_aster_forge_mail_outbox_idempotency_key ON public.aster_forge_mail_outbox USING btree (idempotency_key)
sequence id bigint start 1 increment 1 min 1 max 9223372036854775807 cache 1
table r p 
