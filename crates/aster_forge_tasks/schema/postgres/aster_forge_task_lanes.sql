-- Schema of aster_forge_task_lanes as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.tasks/m20261204_000001_scheduled_tasks (released)
-- entry com.astercosm.forge.tasks/m20261211_000001_tasks (released)
-- entry com.astercosm.forge.tasks/m20261211_000002_task_lanes (released)
-- entry com.astercosm.forge.tasks/m20261212_000001_scheduled_task_events (released)
-- released schema
column lane character varying(64) NOT NULL COLLATE "C"
column namespace character varying(128) NOT NULL COLLATE "C"
constraint "pk-aster_forge_task_lanes" PRIMARY KEY (namespace, lane)
table r p 
-- current schema
column lane character varying(64) NOT NULL COLLATE "C"
column namespace character varying(128) NOT NULL COLLATE "C"
constraint "pk-aster_forge_task_lanes" PRIMARY KEY (namespace, lane)
table r p 
