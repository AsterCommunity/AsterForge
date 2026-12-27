-- Schema of aster_forge_system_config_lock as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.config/m20261204_000001_system_config (released)
-- entry com.astercosm.forge.config/m20261223_000001_system_config_lock (released)
-- released schema
index CREATE UNIQUE INDEX "idx_aster_forge_system_config_lock_name_unique" ON "aster_forge_system_config_lock" ( "name" )
table def "id" "integer" NOT NULL PRIMARY KEY AUTOINCREMENT
table def "name" "varchar" ( 128 ) NOT NULL
table options 
-- current schema
index CREATE UNIQUE INDEX "idx_aster_forge_system_config_lock_name_unique" ON "aster_forge_system_config_lock" ( "name" )
table def "id" "integer" NOT NULL PRIMARY KEY AUTOINCREMENT
table def "name" "varchar" ( 128 ) NOT NULL
table options 
