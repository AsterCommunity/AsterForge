-- Schema of aster_forge_auth_sessions as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.auth.accounts/m20261208_000001_accounts (released)
-- entry com.astercosm.forge.auth.accounts/m20261209_000001_sessions (released)
-- entry com.astercosm.forge.auth.accounts/m20261209_000002_pending_sign_ins (released)
-- entry com.astercosm.forge.auth.accounts/m20261209_000003_username_holds (released)
-- entry com.astercosm.forge.auth.accounts/m20261210_000002_first_account (released)
-- entry com.astercosm.forge.auth.accounts/m20261212_000001_invitations (released)
-- released schema
index CREATE INDEX "idx_aster_forge_auth_sessions_account" ON "aster_forge_auth_sessions" ( "account_id" , "revoked_at" )
index CREATE INDEX "idx_aster_forge_auth_sessions_expiry" ON "aster_forge_auth_sessions" ( "refresh_expires_at" )
index CREATE UNIQUE INDEX "idx_aster_forge_auth_sessions_token_hash" ON "aster_forge_auth_sessions" ( "token_hash" )
table def "account_id" "integer" NOT NULL
table def "created_at" "timestamp_with_timezone_text" NOT NULL
table def "current_access_expires_at" "timestamp_with_timezone_text"
table def "current_issued_at" "timestamp_with_timezone_text"
table def "current_refresh_jti" "varchar" ( 128 )
table def "id" "varchar" ( 64 ) NOT NULL PRIMARY KEY
table def "kind" "varchar" ( 16 ) NOT NULL
table def "opened_by_reset" "boolean" NOT NULL DEFAULT FALSE
table def "previous_refresh_jti" "varchar" ( 128 )
table def "refresh_expires_at" "timestamp_with_timezone_text" NOT NULL
table def "restriction" "varchar" ( 32 ) NOT NULL
table def "revoked_at" "timestamp_with_timezone_text"
table def "rotated_at" "timestamp_with_timezone_text"
table def "session_version" "integer" NOT NULL
table def "signed_in_at" "timestamp_with_timezone_text" NOT NULL
table def "token_hash" "varchar" ( 64 )
table def CONSTRAINT "ck_aster_forge_auth_sessions_kind" CHECK ( ( "kind" = 'browser' AND "token_hash" IS NULL AND "current_refresh_jti" IS NOT NULL AND "current_issued_at" IS NOT NULL AND "current_access_expires_at" IS NOT NULL ) OR ( "kind" = 'bearer' AND "token_hash" IS NOT NULL AND "current_refresh_jti" IS NULL AND "current_issued_at" IS NULL AND "current_access_expires_at" IS NULL AND "previous_refresh_jti" IS NULL AND "restriction" = 'none' AND "opened_by_reset" = FALSE ) )
table def FOREIGN KEY ( "account_id" ) REFERENCES "aster_forge_auth_accounts" ( "id" ) ON DELETE RESTRICT
table options 
-- current schema
index CREATE INDEX "idx_aster_forge_auth_sessions_account" ON "aster_forge_auth_sessions" ( "account_id" , "revoked_at" )
index CREATE INDEX "idx_aster_forge_auth_sessions_expiry" ON "aster_forge_auth_sessions" ( "refresh_expires_at" )
index CREATE UNIQUE INDEX "idx_aster_forge_auth_sessions_token_hash" ON "aster_forge_auth_sessions" ( "token_hash" )
table def "account_id" "integer" NOT NULL
table def "created_at" "timestamp_with_timezone_text" NOT NULL
table def "current_access_expires_at" "timestamp_with_timezone_text"
table def "current_issued_at" "timestamp_with_timezone_text"
table def "current_refresh_jti" "varchar" ( 128 )
table def "id" "varchar" ( 64 ) NOT NULL PRIMARY KEY
table def "kind" "varchar" ( 16 ) NOT NULL
table def "opened_by_reset" "boolean" NOT NULL DEFAULT FALSE
table def "previous_refresh_jti" "varchar" ( 128 )
table def "refresh_expires_at" "timestamp_with_timezone_text" NOT NULL
table def "restriction" "varchar" ( 32 ) NOT NULL
table def "revoked_at" "timestamp_with_timezone_text"
table def "rotated_at" "timestamp_with_timezone_text"
table def "session_version" "integer" NOT NULL
table def "signed_in_at" "timestamp_with_timezone_text" NOT NULL
table def "token_hash" "varchar" ( 64 )
table def CONSTRAINT "ck_aster_forge_auth_sessions_kind" CHECK ( ( "kind" = 'browser' AND "token_hash" IS NULL AND "current_refresh_jti" IS NOT NULL AND "current_issued_at" IS NOT NULL AND "current_access_expires_at" IS NOT NULL ) OR ( "kind" = 'bearer' AND "token_hash" IS NOT NULL AND "current_refresh_jti" IS NULL AND "current_issued_at" IS NULL AND "current_access_expires_at" IS NULL AND "previous_refresh_jti" IS NULL AND "restriction" = 'none' AND "opened_by_reset" = FALSE ) )
table def FOREIGN KEY ( "account_id" ) REFERENCES "aster_forge_auth_accounts" ( "id" ) ON DELETE RESTRICT
table options 
