-- Schema of aster_forge_scheduled_task_events as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.tasks/m20261204_000001_scheduled_tasks (released)
-- entry com.astercosm.forge.tasks/m20261211_000001_tasks (released)
-- entry com.astercosm.forge.tasks/m20261211_000002_task_lanes (released)
-- entry com.astercosm.forge.tasks/m20261212_000001_scheduled_task_events (released)
-- released schema
index CREATE INDEX "idx_aster_forge_scheduled_task_events_finished" ON "aster_forge_scheduled_task_events" ( "namespace" , "finished_at" )
index CREATE INDEX "idx_aster_forge_scheduled_task_events_namespace" ON "aster_forge_scheduled_task_events" ( "namespace" , "id" )
table def "error" "varchar" ( 512 )
table def "error_code" "varchar" ( 64 )
table def "event" "varchar" ( 16 ) NOT NULL
table def "failures" "integer"
table def "finished_at" "timestamp_with_timezone_text" NOT NULL
table def "id" "integer" NOT NULL PRIMARY KEY AUTOINCREMENT
table def "namespace" "varchar" ( 128 ) NOT NULL
table def "started_at" "timestamp_with_timezone_text" NOT NULL
table def "summary" "varchar" ( 512 )
table def "task_name" "varchar" ( 62 ) NOT NULL
table options 
-- current schema
index CREATE INDEX "idx_aster_forge_scheduled_task_events_finished" ON "aster_forge_scheduled_task_events" ( "namespace" , "finished_at" )
index CREATE INDEX "idx_aster_forge_scheduled_task_events_namespace" ON "aster_forge_scheduled_task_events" ( "namespace" , "id" )
table def "error" "varchar" ( 512 )
table def "error_code" "varchar" ( 64 )
table def "event" "varchar" ( 16 ) NOT NULL
table def "failures" "integer"
table def "finished_at" "timestamp_with_timezone_text" NOT NULL
table def "id" "integer" NOT NULL PRIMARY KEY AUTOINCREMENT
table def "namespace" "varchar" ( 128 ) NOT NULL
table def "started_at" "timestamp_with_timezone_text" NOT NULL
table def "summary" "varchar" ( 512 )
table def "task_name" "varchar" ( 62 ) NOT NULL
table options 
