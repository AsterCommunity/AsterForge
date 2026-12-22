-- Schema of aster_forge_runtime_leases as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.runtime/m20261204_000001_runtime_leases (released)
-- released schema
table def "created_at" "timestamp_with_timezone_text" NOT NULL
table def "expires_at" "timestamp_with_timezone_text" NOT NULL
table def "generation" "integer" NOT NULL DEFAULT 0
table def "last_renewed_at" "timestamp_with_timezone_text" NOT NULL
table def "lease_id" "varchar" ( 191 ) NOT NULL PRIMARY KEY
table def "owner_id" "varchar" ( 191 ) NOT NULL
table def "updated_at" "timestamp_with_timezone_text" NOT NULL
table options 
-- current schema
table def "created_at" "timestamp_with_timezone_text" NOT NULL
table def "expires_at" "timestamp_with_timezone_text" NOT NULL
table def "generation" "integer" NOT NULL DEFAULT 0
table def "last_renewed_at" "timestamp_with_timezone_text" NOT NULL
table def "lease_id" "varchar" ( 191 ) NOT NULL PRIMARY KEY
table def "owner_id" "varchar" ( 191 ) NOT NULL
table def "updated_at" "timestamp_with_timezone_text" NOT NULL
table options 
