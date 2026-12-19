-- Schema of aster_forge_auth_verification_tokens as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.auth/m20261203_000001_verification_tokens (released)
-- entry com.astercosm.forge.auth/m20261203_000002_verification_cooldowns (released)
-- released schema
index CREATE INDEX "idx_aster_forge_auth_verification_tokens_expires_at" ON "aster_forge_auth_verification_tokens" ( "expires_at" )
index CREATE UNIQUE INDEX "idx_aster_forge_auth_verification_tokens_token_hash" ON "aster_forge_auth_verification_tokens" ( "token_hash" )
table def "attempts_left" "smallint" NOT NULL
table def "binding" "varchar" ( 320 )
table def "consumed_at" "timestamp_with_timezone_text"
table def "expires_at" "timestamp_with_timezone_text" NOT NULL
table def "issue_id" "varchar" ( 32 ) NOT NULL
table def "issued_at" "timestamp_with_timezone_text" NOT NULL
table def "kind" "varchar" ( 8 ) NOT NULL
table def "purpose" "varchar" ( 128 ) NOT NULL
table def "subject" "varchar" ( 191 ) NOT NULL
table def "target" "varchar" ( 320 )
table def "token_hash" "varchar" ( 64 ) NOT NULL
table def CONSTRAINT "pk-aster_forge_auth_verification_tokens" PRIMARY KEY ( "subject" , "purpose" )
table options 
-- current schema
index CREATE INDEX "idx_aster_forge_auth_verification_tokens_expires_at" ON "aster_forge_auth_verification_tokens" ( "expires_at" )
index CREATE UNIQUE INDEX "idx_aster_forge_auth_verification_tokens_token_hash" ON "aster_forge_auth_verification_tokens" ( "token_hash" )
table def "attempts_left" "smallint" NOT NULL
table def "binding" "varchar" ( 320 )
table def "consumed_at" "timestamp_with_timezone_text"
table def "expires_at" "timestamp_with_timezone_text" NOT NULL
table def "issue_id" "varchar" ( 32 ) NOT NULL
table def "issued_at" "timestamp_with_timezone_text" NOT NULL
table def "kind" "varchar" ( 8 ) NOT NULL
table def "purpose" "varchar" ( 128 ) NOT NULL
table def "subject" "varchar" ( 191 ) NOT NULL
table def "target" "varchar" ( 320 )
table def "token_hash" "varchar" ( 64 ) NOT NULL
table def CONSTRAINT "pk-aster_forge_auth_verification_tokens" PRIMARY KEY ( "subject" , "purpose" )
table options 
