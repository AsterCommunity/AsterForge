-- Schema of aster_forge_system_config as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.config/m20261204_000001_system_config (released)
-- entry com.astercosm.forge.config/m20261223_000001_system_config_lock (released)
-- released schema
index CREATE UNIQUE INDEX "idx_aster_forge_system_config_key_unique" ON "aster_forge_system_config" ( "key" )
table def "category" "varchar" ( 64 ) NOT NULL
table def "description" "varchar" ( 512 ) NOT NULL
table def "id" "integer" NOT NULL PRIMARY KEY AUTOINCREMENT
table def "is_sensitive" "boolean" NOT NULL DEFAULT FALSE
table def "key" "varchar" ( 128 ) NOT NULL
table def "namespace" "varchar" ( 64 ) NOT NULL DEFAULT ''
table def "requires_restart" "boolean" NOT NULL DEFAULT FALSE
table def "source" "varchar" ( 16 ) NOT NULL DEFAULT 'system'
table def "updated_at" "timestamp_with_timezone_text" NOT NULL
table def "updated_by" "integer"
table def "value" "text" NOT NULL
table def "value_type" "varchar" ( 32 ) NOT NULL DEFAULT 'string'
table def "visibility" "varchar" ( 16 ) NOT NULL DEFAULT 'private'
table options 
-- current schema
index CREATE UNIQUE INDEX "idx_aster_forge_system_config_key_unique" ON "aster_forge_system_config" ( "key" )
table def "category" "varchar" ( 64 ) NOT NULL
table def "description" "varchar" ( 512 ) NOT NULL
table def "id" "integer" NOT NULL PRIMARY KEY AUTOINCREMENT
table def "is_sensitive" "boolean" NOT NULL DEFAULT FALSE
table def "key" "varchar" ( 128 ) NOT NULL
table def "namespace" "varchar" ( 64 ) NOT NULL DEFAULT ''
table def "requires_restart" "boolean" NOT NULL DEFAULT FALSE
table def "source" "varchar" ( 16 ) NOT NULL DEFAULT 'system'
table def "updated_at" "timestamp_with_timezone_text" NOT NULL
table def "updated_by" "integer"
table def "value" "text" NOT NULL
table def "value_type" "varchar" ( 32 ) NOT NULL DEFAULT 'string'
table def "visibility" "varchar" ( 16 ) NOT NULL DEFAULT 'private'
table options 
