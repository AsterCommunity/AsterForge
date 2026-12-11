-- Schema of aster_forge_auth_totp_factors as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.auth.mfa/m20261203_000001_totp_factors (released)
-- entry com.astercosm.forge.auth.mfa/m20261203_000002_recovery_codes (released)
-- released schema
table def "account_id" "integer" NOT NULL PRIMARY KEY
table def "enabled_at" "timestamp_with_timezone_text"
table def "last_used_step" "integer"
table def "pending_envelope" "varchar" ( 512 )
table def "pending_expires_at" "timestamp_with_timezone_text"
table def "secret_envelope" "varchar" ( 512 )
table def "updated_at" "timestamp_with_timezone_text" NOT NULL
table def FOREIGN KEY ( "account_id" ) REFERENCES "aster_forge_auth_accounts" ( "id" ) ON DELETE RESTRICT
table options 
-- current schema
table def "account_id" "integer" NOT NULL PRIMARY KEY
table def "enabled_at" "timestamp_with_timezone_text"
table def "last_used_step" "integer"
table def "pending_envelope" "varchar" ( 512 )
table def "pending_expires_at" "timestamp_with_timezone_text"
table def "secret_envelope" "varchar" ( 512 )
table def "updated_at" "timestamp_with_timezone_text" NOT NULL
table def FOREIGN KEY ( "account_id" ) REFERENCES "aster_forge_auth_accounts" ( "id" ) ON DELETE RESTRICT
table options 
