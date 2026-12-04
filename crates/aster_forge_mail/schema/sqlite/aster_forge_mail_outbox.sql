-- Schema of aster_forge_mail_outbox as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.mail/m20261204_000001_mail_outbox (released)
-- released schema
index CREATE INDEX "idx_aster_forge_mail_outbox_due" ON "aster_forge_mail_outbox" ( "status" , "next_attempt_at" , "created_at" )
index CREATE INDEX "idx_aster_forge_mail_outbox_processing" ON "aster_forge_mail_outbox" ( "status" , "processing_started_at" , "created_at" )
index CREATE INDEX "idx_aster_forge_mail_outbox_sent_at" ON "aster_forge_mail_outbox" ( "sent_at" )
table def "attempt_count" "integer" NOT NULL DEFAULT 0
table def "created_at" "timestamp_with_timezone_text" NOT NULL
table def "id" "integer" NOT NULL PRIMARY KEY AUTOINCREMENT
table def "last_error" "text"
table def "next_attempt_at" "timestamp_with_timezone_text" NOT NULL
table def "payload_json" "text" NOT NULL
table def "processing_started_at" "timestamp_with_timezone_text"
table def "sent_at" "timestamp_with_timezone_text"
table def "state_version" "integer" NOT NULL DEFAULT 0
table def "status" "varchar" ( 16 ) NOT NULL
table def "template_code" "varchar" ( 64 ) NOT NULL
table def "to_address" "varchar" ( 255 ) NOT NULL
table def "to_name" "varchar" ( 255 )
table def "updated_at" "timestamp_with_timezone_text" NOT NULL
table options 
-- current schema
index CREATE INDEX "idx_aster_forge_mail_outbox_due" ON "aster_forge_mail_outbox" ( "status" , "next_attempt_at" , "created_at" )
index CREATE INDEX "idx_aster_forge_mail_outbox_processing" ON "aster_forge_mail_outbox" ( "status" , "processing_started_at" , "created_at" )
index CREATE INDEX "idx_aster_forge_mail_outbox_sent_at" ON "aster_forge_mail_outbox" ( "sent_at" )
table def "attempt_count" "integer" NOT NULL DEFAULT 0
table def "created_at" "timestamp_with_timezone_text" NOT NULL
table def "id" "integer" NOT NULL PRIMARY KEY AUTOINCREMENT
table def "last_error" "text"
table def "next_attempt_at" "timestamp_with_timezone_text" NOT NULL
table def "payload_json" "text" NOT NULL
table def "processing_started_at" "timestamp_with_timezone_text"
table def "sent_at" "timestamp_with_timezone_text"
table def "state_version" "integer" NOT NULL DEFAULT 0
table def "status" "varchar" ( 16 ) NOT NULL
table def "template_code" "varchar" ( 64 ) NOT NULL
table def "to_address" "varchar" ( 255 ) NOT NULL
table def "to_name" "varchar" ( 255 )
table def "updated_at" "timestamp_with_timezone_text" NOT NULL
table options 
