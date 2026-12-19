-- Schema of aster_forge_scheduled_tasks as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.tasks/m20261204_000001_scheduled_tasks (released)
-- entry com.astercosm.forge.tasks/m20261211_000001_tasks (released)
-- entry com.astercosm.forge.tasks/m20261211_000002_task_lanes (released)
-- entry com.astercosm.forge.tasks/m20261212_000001_scheduled_task_events (released)
-- released schema
column claim_expires_at timestamp with time zone
column claim_owner_id character varying(191) COLLATE "C"
column consecutive_failures integer NOT NULL DEFAULT 0
column created_at timestamp with time zone NOT NULL
column display_name character varying(191) NOT NULL
column failing_since timestamp with time zone
column failure_severity character varying(16)
column last_claimed_at timestamp with time zone
column last_error character varying(512)
column last_error_code character varying(64)
column last_finished_at timestamp with time zone
column last_summary character varying(512)
column last_worked_at timestamp with time zone
column namespace character varying(128) NOT NULL COLLATE "C"
column next_run_at timestamp with time zone NOT NULL
column task_id character varying(191) NOT NULL COLLATE "C"
column task_name character varying(62) NOT NULL COLLATE "C"
column updated_at timestamp with time zone NOT NULL
constraint aster_forge_scheduled_tasks_pkey PRIMARY KEY (task_id)
index CREATE INDEX idx_aster_forge_scheduled_tasks_next_run ON public.aster_forge_scheduled_tasks USING btree (next_run_at)
index CREATE UNIQUE INDEX idx_aster_forge_scheduled_tasks_namespace_name ON public.aster_forge_scheduled_tasks USING btree (namespace, task_name)
table r p 
-- current schema
column claim_expires_at timestamp with time zone
column claim_owner_id character varying(191) COLLATE "C"
column consecutive_failures integer NOT NULL DEFAULT 0
column created_at timestamp with time zone NOT NULL
column display_name character varying(191) NOT NULL
column failing_since timestamp with time zone
column failure_severity character varying(16)
column last_claimed_at timestamp with time zone
column last_error character varying(512)
column last_error_code character varying(64)
column last_finished_at timestamp with time zone
column last_summary character varying(512)
column last_worked_at timestamp with time zone
column namespace character varying(128) NOT NULL COLLATE "C"
column next_run_at timestamp with time zone NOT NULL
column task_id character varying(191) NOT NULL COLLATE "C"
column task_name character varying(62) NOT NULL COLLATE "C"
column updated_at timestamp with time zone NOT NULL
constraint aster_forge_scheduled_tasks_pkey PRIMARY KEY (task_id)
index CREATE INDEX idx_aster_forge_scheduled_tasks_next_run ON public.aster_forge_scheduled_tasks USING btree (next_run_at)
index CREATE UNIQUE INDEX idx_aster_forge_scheduled_tasks_namespace_name ON public.aster_forge_scheduled_tasks USING btree (namespace, task_name)
table r p 
