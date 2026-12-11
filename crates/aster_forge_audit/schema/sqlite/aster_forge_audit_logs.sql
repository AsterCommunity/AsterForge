-- Schema of aster_forge_audit_logs as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.audit/m20261204_000001_audit_logs (released)
-- released schema
index CREATE INDEX "idx_aster_forge_audit_logs_action" ON "aster_forge_audit_logs" ( "action" )
index CREATE INDEX "idx_aster_forge_audit_logs_action_created_id" ON "aster_forge_audit_logs" ( "action" , "created_at" , "id" )
index CREATE INDEX "idx_aster_forge_audit_logs_action_created_user" ON "aster_forge_audit_logs" ( "action" , "created_at" , "user_id" )
index CREATE INDEX "idx_aster_forge_audit_logs_created_at" ON "aster_forge_audit_logs" ( "created_at" )
index CREATE INDEX "idx_aster_forge_audit_logs_created_id" ON "aster_forge_audit_logs" ( "created_at" , "id" )
index CREATE INDEX "idx_aster_forge_audit_logs_entity_type_created_id" ON "aster_forge_audit_logs" ( "entity_type" , "created_at" , "id" )
index CREATE INDEX "idx_aster_forge_audit_logs_user_created_id" ON "aster_forge_audit_logs" ( "user_id" , "created_at" , "id" )
index CREATE INDEX "idx_aster_forge_audit_logs_user_id" ON "aster_forge_audit_logs" ( "user_id" )
index CREATE UNIQUE INDEX "idx_aster_forge_audit_logs_idempotency_key" ON "aster_forge_audit_logs" ( "idempotency_key" )
table def "action" "varchar" ( 64 ) NOT NULL
table def "created_at" "timestamp_with_timezone_text" NOT NULL
table def "details" "text"
table def "entity_id" "integer"
table def "entity_name" "varchar" ( 255 )
table def "entity_type" "varchar" ( 64 ) NOT NULL
table def "id" "integer" NOT NULL PRIMARY KEY AUTOINCREMENT
table def "idempotency_key" "varchar" ( 191 ) NOT NULL
table def "ip_address" "varchar" ( 128 )
table def "request_digest" "blob" ( 32 ) NOT NULL
table def "truncated" "varchar" ( 255 )
table def "user_agent" "varchar" ( 512 )
table def "user_id" "integer" NOT NULL DEFAULT 0
table options 
-- current schema
index CREATE INDEX "idx_aster_forge_audit_logs_action" ON "aster_forge_audit_logs" ( "action" )
index CREATE INDEX "idx_aster_forge_audit_logs_action_created_id" ON "aster_forge_audit_logs" ( "action" , "created_at" , "id" )
index CREATE INDEX "idx_aster_forge_audit_logs_action_created_user" ON "aster_forge_audit_logs" ( "action" , "created_at" , "user_id" )
index CREATE INDEX "idx_aster_forge_audit_logs_created_at" ON "aster_forge_audit_logs" ( "created_at" )
index CREATE INDEX "idx_aster_forge_audit_logs_created_id" ON "aster_forge_audit_logs" ( "created_at" , "id" )
index CREATE INDEX "idx_aster_forge_audit_logs_entity_type_created_id" ON "aster_forge_audit_logs" ( "entity_type" , "created_at" , "id" )
index CREATE INDEX "idx_aster_forge_audit_logs_user_created_id" ON "aster_forge_audit_logs" ( "user_id" , "created_at" , "id" )
index CREATE INDEX "idx_aster_forge_audit_logs_user_id" ON "aster_forge_audit_logs" ( "user_id" )
index CREATE UNIQUE INDEX "idx_aster_forge_audit_logs_idempotency_key" ON "aster_forge_audit_logs" ( "idempotency_key" )
table def "action" "varchar" ( 64 ) NOT NULL
table def "created_at" "timestamp_with_timezone_text" NOT NULL
table def "details" "text"
table def "entity_id" "integer"
table def "entity_name" "varchar" ( 255 )
table def "entity_type" "varchar" ( 64 ) NOT NULL
table def "id" "integer" NOT NULL PRIMARY KEY AUTOINCREMENT
table def "idempotency_key" "varchar" ( 191 ) NOT NULL
table def "ip_address" "varchar" ( 128 )
table def "request_digest" "blob" ( 32 ) NOT NULL
table def "truncated" "varchar" ( 255 )
table def "user_agent" "varchar" ( 512 )
table def "user_id" "integer" NOT NULL DEFAULT 0
table options 
