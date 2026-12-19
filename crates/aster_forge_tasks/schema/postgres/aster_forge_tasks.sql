-- Schema of aster_forge_tasks as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.tasks/m20261204_000001_scheduled_tasks (released)
-- entry com.astercosm.forge.tasks/m20261211_000001_tasks (released)
-- entry com.astercosm.forge.tasks/m20261211_000002_task_lanes (released)
-- entry com.astercosm.forge.tasks/m20261212_000001_scheduled_task_events (released)
-- released schema
column attempt_count integer NOT NULL
column claimed_by character varying(40) COLLATE "C"
column created_at timestamp with time zone NOT NULL
column dedupe_key character varying(191) COLLATE "C"
column display_name character varying(512) NOT NULL
column error_code character varying(64)
column failure_retry character varying(8) COLLATE "C"
column finished_at timestamp with time zone
column id bigint NOT NULL IDENTITY d
column kind character varying(64) NOT NULL COLLATE "C"
column last_error text
column last_heartbeat_at timestamp with time zone
column lease_expires_at timestamp with time zone
column namespace character varying(128) NOT NULL COLLATE "C"
column next_run_at timestamp with time zone NOT NULL
column payload_json text NOT NULL
column processing_started_at timestamp with time zone
column processing_token bigint NOT NULL
column progress_current bigint NOT NULL
column progress_total bigint NOT NULL
column quarantined_at timestamp with time zone
column quarantined_for character varying(16) COLLATE "C"
column result_json text
column started_at timestamp with time zone
column state_json text
column status character varying(16) NOT NULL COLLATE "C"
column status_text character varying(255)
column steps_json text
column subject character varying(191) COLLATE "C"
column target character varying(191) COLLATE "C"
column updated_at timestamp with time zone NOT NULL
constraint aster_forge_tasks_pkey PRIMARY KEY (id)
index CREATE INDEX idx_aster_forge_tasks_due ON public.aster_forge_tasks USING btree (namespace, status, next_run_at)
index CREATE INDEX idx_aster_forge_tasks_finished ON public.aster_forge_tasks USING btree (namespace, finished_at)
index CREATE INDEX idx_aster_forge_tasks_lease ON public.aster_forge_tasks USING btree (namespace, status, lease_expires_at)
index CREATE INDEX idx_aster_forge_tasks_quarantined ON public.aster_forge_tasks USING btree (namespace, quarantined_at)
index CREATE INDEX idx_aster_forge_tasks_subject ON public.aster_forge_tasks USING btree (namespace, subject, id)
index CREATE INDEX idx_aster_forge_tasks_target ON public.aster_forge_tasks USING btree (namespace, kind, target, id)
index CREATE UNIQUE INDEX idx_aster_forge_tasks_dedupe ON public.aster_forge_tasks USING btree (namespace, dedupe_key)
sequence id bigint start 1 increment 1 min 1 max 9223372036854775807 cache 1
table r p 
-- current schema
column attempt_count integer NOT NULL
column claimed_by character varying(40) COLLATE "C"
column created_at timestamp with time zone NOT NULL
column dedupe_key character varying(191) COLLATE "C"
column display_name character varying(512) NOT NULL
column error_code character varying(64)
column failure_retry character varying(8) COLLATE "C"
column finished_at timestamp with time zone
column id bigint NOT NULL IDENTITY d
column kind character varying(64) NOT NULL COLLATE "C"
column last_error text
column last_heartbeat_at timestamp with time zone
column lease_expires_at timestamp with time zone
column namespace character varying(128) NOT NULL COLLATE "C"
column next_run_at timestamp with time zone NOT NULL
column payload_json text NOT NULL
column processing_started_at timestamp with time zone
column processing_token bigint NOT NULL
column progress_current bigint NOT NULL
column progress_total bigint NOT NULL
column quarantined_at timestamp with time zone
column quarantined_for character varying(16) COLLATE "C"
column result_json text
column started_at timestamp with time zone
column state_json text
column status character varying(16) NOT NULL COLLATE "C"
column status_text character varying(255)
column steps_json text
column subject character varying(191) COLLATE "C"
column target character varying(191) COLLATE "C"
column updated_at timestamp with time zone NOT NULL
constraint aster_forge_tasks_pkey PRIMARY KEY (id)
index CREATE INDEX idx_aster_forge_tasks_due ON public.aster_forge_tasks USING btree (namespace, status, next_run_at)
index CREATE INDEX idx_aster_forge_tasks_finished ON public.aster_forge_tasks USING btree (namespace, finished_at)
index CREATE INDEX idx_aster_forge_tasks_lease ON public.aster_forge_tasks USING btree (namespace, status, lease_expires_at)
index CREATE INDEX idx_aster_forge_tasks_quarantined ON public.aster_forge_tasks USING btree (namespace, quarantined_at)
index CREATE INDEX idx_aster_forge_tasks_subject ON public.aster_forge_tasks USING btree (namespace, subject, id)
index CREATE INDEX idx_aster_forge_tasks_target ON public.aster_forge_tasks USING btree (namespace, kind, target, id)
index CREATE UNIQUE INDEX idx_aster_forge_tasks_dedupe ON public.aster_forge_tasks USING btree (namespace, dedupe_key)
sequence id bigint start 1 increment 1 min 1 max 9223372036854775807 cache 1
table r p 
