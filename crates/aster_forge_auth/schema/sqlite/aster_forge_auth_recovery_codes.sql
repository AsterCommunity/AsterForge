-- Schema of aster_forge_auth_recovery_codes as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.auth.mfa/m20261203_000001_totp_factors (released)
-- entry com.astercosm.forge.auth.mfa/m20261203_000002_recovery_codes (released)
-- released schema
index CREATE UNIQUE INDEX "idx_aster_forge_auth_recovery_codes_account_hash" ON "aster_forge_auth_recovery_codes" ( "account_id" , "code_hash" )
table def "account_id" "integer" NOT NULL
table def "code_hash" "varchar" ( 64 ) NOT NULL
table def "created_at" "timestamp_with_timezone_text" NOT NULL
table def "id" "integer" NOT NULL PRIMARY KEY AUTOINCREMENT
table def "used_at" "timestamp_with_timezone_text"
table def FOREIGN KEY ( "account_id" ) REFERENCES "aster_forge_auth_accounts" ( "id" ) ON DELETE RESTRICT
table options 
-- current schema
index CREATE UNIQUE INDEX "idx_aster_forge_auth_recovery_codes_account_hash" ON "aster_forge_auth_recovery_codes" ( "account_id" , "code_hash" )
table def "account_id" "integer" NOT NULL
table def "code_hash" "varchar" ( 64 ) NOT NULL
table def "created_at" "timestamp_with_timezone_text" NOT NULL
table def "id" "integer" NOT NULL PRIMARY KEY AUTOINCREMENT
table def "used_at" "timestamp_with_timezone_text"
table def FOREIGN KEY ( "account_id" ) REFERENCES "aster_forge_auth_accounts" ( "id" ) ON DELETE RESTRICT
table options 
