-- Schema of aster_forge_scheduled_tasks as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.tasks/m20261204_000001_scheduled_tasks (released)
-- released schema
index CREATE INDEX "idx_aster_forge_scheduled_tasks_next_run" ON "aster_forge_scheduled_tasks" ( "next_run_at" )
index CREATE UNIQUE INDEX "idx_aster_forge_scheduled_tasks_namespace_name" ON "aster_forge_scheduled_tasks" ( "namespace" , "task_name" )
table def "claim_expires_at" "timestamp_with_timezone_text"
table def "claim_owner_id" "varchar" ( 191 )
table def "created_at" "timestamp_with_timezone_text" NOT NULL
table def "display_name" "varchar" ( 191 ) NOT NULL
table def "last_claimed_at" "timestamp_with_timezone_text"
table def "last_finished_at" "timestamp_with_timezone_text"
table def "namespace" "varchar" ( 128 ) NOT NULL
table def "next_run_at" "timestamp_with_timezone_text" NOT NULL
table def "task_id" "varchar" ( 191 ) NOT NULL PRIMARY KEY
table def "task_name" "varchar" ( 62 ) NOT NULL
table def "updated_at" "timestamp_with_timezone_text" NOT NULL
table options 
-- current schema
index CREATE INDEX "idx_aster_forge_scheduled_tasks_next_run" ON "aster_forge_scheduled_tasks" ( "next_run_at" )
index CREATE UNIQUE INDEX "idx_aster_forge_scheduled_tasks_namespace_name" ON "aster_forge_scheduled_tasks" ( "namespace" , "task_name" )
table def "claim_expires_at" "timestamp_with_timezone_text"
table def "claim_owner_id" "varchar" ( 191 )
table def "created_at" "timestamp_with_timezone_text" NOT NULL
table def "display_name" "varchar" ( 191 ) NOT NULL
table def "last_claimed_at" "timestamp_with_timezone_text"
table def "last_finished_at" "timestamp_with_timezone_text"
table def "namespace" "varchar" ( 128 ) NOT NULL
table def "next_run_at" "timestamp_with_timezone_text" NOT NULL
table def "task_id" "varchar" ( 191 ) NOT NULL PRIMARY KEY
table def "task_name" "varchar" ( 62 ) NOT NULL
table def "updated_at" "timestamp_with_timezone_text" NOT NULL
table options 
