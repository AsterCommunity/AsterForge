-- Schema of aster_forge_auth_verification_cooldowns as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.auth/m20261203_000001_verification_tokens (released)
-- entry com.astercosm.forge.auth/m20261203_000002_verification_cooldowns (released)
-- released schema
index CREATE INDEX "idx_aster_forge_auth_verification_cooldowns_available_at" ON "aster_forge_auth_verification_cooldowns" ( "available_at" )
table def "available_at" "timestamp_with_timezone_text" NOT NULL
table def "period_secs" "integer" NOT NULL
table def "purpose" "varchar" ( 128 ) NOT NULL
table def "slot" "smallint" NOT NULL
table def "subject_digest" "varchar" ( 64 ) NOT NULL
table def CONSTRAINT "pk-aster_forge_auth_verification_cooldowns" PRIMARY KEY ( "subject_digest" , "purpose" , "period_secs" , "slot" )
table options 
-- current schema
index CREATE INDEX "idx_aster_forge_auth_verification_cooldowns_available_at" ON "aster_forge_auth_verification_cooldowns" ( "available_at" )
table def "available_at" "timestamp_with_timezone_text" NOT NULL
table def "period_secs" "integer" NOT NULL
table def "purpose" "varchar" ( 128 ) NOT NULL
table def "slot" "smallint" NOT NULL
table def "subject_digest" "varchar" ( 64 ) NOT NULL
table def CONSTRAINT "pk-aster_forge_auth_verification_cooldowns" PRIMARY KEY ( "subject_digest" , "purpose" , "period_secs" , "slot" )
table options 
