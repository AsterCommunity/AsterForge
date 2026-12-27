-- Schema of aster_forge_scheduled_task_events as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.tasks/m20261204_000001_scheduled_tasks (released)
-- entry com.astercosm.forge.tasks/m20261211_000001_tasks (released)
-- entry com.astercosm.forge.tasks/m20261211_000002_task_lanes (released)
-- entry com.astercosm.forge.tasks/m20261212_000001_scheduled_task_events (released)
-- released schema
column error character varying(512)
column error_code character varying(64)
column event character varying(16) NOT NULL COLLATE "C"
column failures integer
column finished_at timestamp with time zone NOT NULL
column id bigint NOT NULL IDENTITY d
column namespace character varying(128) NOT NULL COLLATE "C"
column started_at timestamp with time zone NOT NULL
column summary character varying(512)
column task_name character varying(62) NOT NULL COLLATE "C"
constraint aster_forge_scheduled_task_events_pkey PRIMARY KEY (id)
index CREATE INDEX idx_aster_forge_scheduled_task_events_finished ON public.aster_forge_scheduled_task_events USING btree (namespace, finished_at)
index CREATE INDEX idx_aster_forge_scheduled_task_events_namespace ON public.aster_forge_scheduled_task_events USING btree (namespace, id)
sequence id bigint start 1 increment 1 min 1 max 9223372036854775807 cache 1
table r p 
-- current schema
column error character varying(512)
column error_code character varying(64)
column event character varying(16) NOT NULL COLLATE "C"
column failures integer
column finished_at timestamp with time zone NOT NULL
column id bigint NOT NULL IDENTITY d
column namespace character varying(128) NOT NULL COLLATE "C"
column started_at timestamp with time zone NOT NULL
column summary character varying(512)
column task_name character varying(62) NOT NULL COLLATE "C"
constraint aster_forge_scheduled_task_events_pkey PRIMARY KEY (id)
index CREATE INDEX idx_aster_forge_scheduled_task_events_finished ON public.aster_forge_scheduled_task_events USING btree (namespace, finished_at)
index CREATE INDEX idx_aster_forge_scheduled_task_events_namespace ON public.aster_forge_scheduled_task_events USING btree (namespace, id)
sequence id bigint start 1 increment 1 min 1 max 9223372036854775807 cache 1
table r p 
