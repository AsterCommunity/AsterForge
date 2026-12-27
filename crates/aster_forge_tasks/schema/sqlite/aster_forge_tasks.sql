-- Schema of aster_forge_tasks as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.tasks/m20261204_000001_scheduled_tasks (released)
-- entry com.astercosm.forge.tasks/m20261211_000001_tasks (released)
-- entry com.astercosm.forge.tasks/m20261211_000002_task_lanes (released)
-- entry com.astercosm.forge.tasks/m20261212_000001_scheduled_task_events (released)
-- released schema
index CREATE INDEX "idx_aster_forge_tasks_due" ON "aster_forge_tasks" ( "namespace" , "status" , "next_run_at" )
index CREATE INDEX "idx_aster_forge_tasks_finished" ON "aster_forge_tasks" ( "namespace" , "finished_at" )
index CREATE INDEX "idx_aster_forge_tasks_lease" ON "aster_forge_tasks" ( "namespace" , "status" , "lease_expires_at" )
index CREATE INDEX "idx_aster_forge_tasks_quarantined" ON "aster_forge_tasks" ( "namespace" , "quarantined_at" )
index CREATE INDEX "idx_aster_forge_tasks_subject" ON "aster_forge_tasks" ( "namespace" , "subject" , "id" )
index CREATE INDEX "idx_aster_forge_tasks_target" ON "aster_forge_tasks" ( "namespace" , "kind" , "target" , "id" )
index CREATE UNIQUE INDEX "idx_aster_forge_tasks_dedupe" ON "aster_forge_tasks" ( "namespace" , "dedupe_key" )
table def "attempt_count" "integer" NOT NULL
table def "claimed_by" "varchar" ( 40 )
table def "created_at" "timestamp_with_timezone_text" NOT NULL
table def "dedupe_key" "varchar" ( 191 )
table def "display_name" "varchar" ( 512 ) NOT NULL
table def "error_code" "varchar" ( 64 )
table def "failure_retry" "varchar" ( 8 )
table def "finished_at" "timestamp_with_timezone_text"
table def "id" "integer" NOT NULL PRIMARY KEY AUTOINCREMENT
table def "kind" "varchar" ( 64 ) NOT NULL
table def "last_error" "text"
table def "last_heartbeat_at" "timestamp_with_timezone_text"
table def "lease_expires_at" "timestamp_with_timezone_text"
table def "namespace" "varchar" ( 128 ) NOT NULL
table def "next_run_at" "timestamp_with_timezone_text" NOT NULL
table def "payload_json" "text" NOT NULL
table def "processing_started_at" "timestamp_with_timezone_text"
table def "processing_token" "integer" NOT NULL
table def "progress_current" "integer" NOT NULL
table def "progress_total" "integer" NOT NULL
table def "quarantined_at" "timestamp_with_timezone_text"
table def "quarantined_for" "varchar" ( 16 )
table def "result_json" "text"
table def "started_at" "timestamp_with_timezone_text"
table def "state_json" "text"
table def "status" "varchar" ( 16 ) NOT NULL
table def "status_text" "varchar" ( 255 )
table def "steps_json" "text"
table def "subject" "varchar" ( 191 )
table def "target" "varchar" ( 191 )
table def "updated_at" "timestamp_with_timezone_text" NOT NULL
table options 
-- current schema
index CREATE INDEX "idx_aster_forge_tasks_due" ON "aster_forge_tasks" ( "namespace" , "status" , "next_run_at" )
index CREATE INDEX "idx_aster_forge_tasks_finished" ON "aster_forge_tasks" ( "namespace" , "finished_at" )
index CREATE INDEX "idx_aster_forge_tasks_lease" ON "aster_forge_tasks" ( "namespace" , "status" , "lease_expires_at" )
index CREATE INDEX "idx_aster_forge_tasks_quarantined" ON "aster_forge_tasks" ( "namespace" , "quarantined_at" )
index CREATE INDEX "idx_aster_forge_tasks_subject" ON "aster_forge_tasks" ( "namespace" , "subject" , "id" )
index CREATE INDEX "idx_aster_forge_tasks_target" ON "aster_forge_tasks" ( "namespace" , "kind" , "target" , "id" )
index CREATE UNIQUE INDEX "idx_aster_forge_tasks_dedupe" ON "aster_forge_tasks" ( "namespace" , "dedupe_key" )
table def "attempt_count" "integer" NOT NULL
table def "claimed_by" "varchar" ( 40 )
table def "created_at" "timestamp_with_timezone_text" NOT NULL
table def "dedupe_key" "varchar" ( 191 )
table def "display_name" "varchar" ( 512 ) NOT NULL
table def "error_code" "varchar" ( 64 )
table def "failure_retry" "varchar" ( 8 )
table def "finished_at" "timestamp_with_timezone_text"
table def "id" "integer" NOT NULL PRIMARY KEY AUTOINCREMENT
table def "kind" "varchar" ( 64 ) NOT NULL
table def "last_error" "text"
table def "last_heartbeat_at" "timestamp_with_timezone_text"
table def "lease_expires_at" "timestamp_with_timezone_text"
table def "namespace" "varchar" ( 128 ) NOT NULL
table def "next_run_at" "timestamp_with_timezone_text" NOT NULL
table def "payload_json" "text" NOT NULL
table def "processing_started_at" "timestamp_with_timezone_text"
table def "processing_token" "integer" NOT NULL
table def "progress_current" "integer" NOT NULL
table def "progress_total" "integer" NOT NULL
table def "quarantined_at" "timestamp_with_timezone_text"
table def "quarantined_for" "varchar" ( 16 )
table def "result_json" "text"
table def "started_at" "timestamp_with_timezone_text"
table def "state_json" "text"
table def "status" "varchar" ( 16 ) NOT NULL
table def "status_text" "varchar" ( 255 )
table def "steps_json" "text"
table def "subject" "varchar" ( 191 )
table def "target" "varchar" ( 191 )
table def "updated_at" "timestamp_with_timezone_text" NOT NULL
table options 
