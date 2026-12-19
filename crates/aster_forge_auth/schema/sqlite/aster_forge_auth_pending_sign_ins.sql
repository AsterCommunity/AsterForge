-- Schema of aster_forge_auth_pending_sign_ins as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.auth.accounts/m20261208_000001_accounts (released)
-- entry com.astercosm.forge.auth.accounts/m20261209_000001_sessions (released)
-- entry com.astercosm.forge.auth.accounts/m20261209_000002_pending_sign_ins (released)
-- entry com.astercosm.forge.auth.accounts/m20261209_000003_username_holds (released)
-- entry com.astercosm.forge.auth.accounts/m20261210_000002_first_account (released)
-- entry com.astercosm.forge.auth.accounts/m20261212_000001_invitations (released)
-- released schema
index CREATE INDEX "idx_aster_forge_auth_pending_sign_ins_account" ON "aster_forge_auth_pending_sign_ins" ( "account_id" , "created_at" )
index CREATE INDEX "idx_aster_forge_auth_pending_sign_ins_expiry" ON "aster_forge_auth_pending_sign_ins" ( "expires_at" )
index CREATE UNIQUE INDEX "idx_aster_forge_auth_pending_sign_ins_token_hash" ON "aster_forge_auth_pending_sign_ins" ( "token_hash" )
table def "account_id" "integer" NOT NULL
table def "created_at" "timestamp_with_timezone_text" NOT NULL
table def "expires_at" "timestamp_with_timezone_text" NOT NULL
table def "id" "varchar" ( 64 ) NOT NULL PRIMARY KEY
table def "opened_by_reset" "boolean" NOT NULL DEFAULT FALSE
table def "session_version" "integer" NOT NULL
table def "token_hash" "varchar" ( 64 ) NOT NULL
table def FOREIGN KEY ( "account_id" ) REFERENCES "aster_forge_auth_accounts" ( "id" ) ON DELETE RESTRICT
table options 
-- current schema
index CREATE INDEX "idx_aster_forge_auth_pending_sign_ins_account" ON "aster_forge_auth_pending_sign_ins" ( "account_id" , "created_at" )
index CREATE INDEX "idx_aster_forge_auth_pending_sign_ins_expiry" ON "aster_forge_auth_pending_sign_ins" ( "expires_at" )
index CREATE UNIQUE INDEX "idx_aster_forge_auth_pending_sign_ins_token_hash" ON "aster_forge_auth_pending_sign_ins" ( "token_hash" )
table def "account_id" "integer" NOT NULL
table def "created_at" "timestamp_with_timezone_text" NOT NULL
table def "expires_at" "timestamp_with_timezone_text" NOT NULL
table def "id" "varchar" ( 64 ) NOT NULL PRIMARY KEY
table def "opened_by_reset" "boolean" NOT NULL DEFAULT FALSE
table def "session_version" "integer" NOT NULL
table def "token_hash" "varchar" ( 64 ) NOT NULL
table def FOREIGN KEY ( "account_id" ) REFERENCES "aster_forge_auth_accounts" ( "id" ) ON DELETE RESTRICT
table options 
