-- Schema of aster_forge_auth_accounts as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.auth.accounts/m20261208_000001_accounts (released)
-- entry com.astercosm.forge.auth.accounts/m20261209_000001_sessions (released)
-- entry com.astercosm.forge.auth.accounts/m20261209_000002_pending_sign_ins (released)
-- entry com.astercosm.forge.auth.accounts/m20261209_000003_username_holds (released)
-- entry com.astercosm.forge.auth.accounts/m20261210_000002_first_account (released)
-- entry com.astercosm.forge.auth.accounts/m20261212_000001_invitations (released)
-- released schema
index CREATE INDEX "idx_aster_forge_auth_accounts_created" ON "aster_forge_auth_accounts" ( "deleted_at" , "created_at" , "id" )
index CREATE INDEX "idx_aster_forge_auth_accounts_status" ON "aster_forge_auth_accounts" ( "deleted_at" , "status" , "created_at" , "id" )
index CREATE UNIQUE INDEX "idx_aster_forge_auth_accounts_email" ON "aster_forge_auth_accounts" ( "email" )
index CREATE UNIQUE INDEX "idx_aster_forge_auth_accounts_public_id" ON "aster_forge_auth_accounts" ( "public_id" )
index CREATE UNIQUE INDEX "idx_aster_forge_auth_accounts_username" ON "aster_forge_auth_accounts" ( "username" )
table def "access_review_due" "boolean" NOT NULL DEFAULT FALSE
table def "created_at" "timestamp_with_timezone_text" NOT NULL
table def "deleted_at" "timestamp_with_timezone_text"
table def "email" "varchar" ( 254 )
table def "email_proven_at" "timestamp_with_timezone_text"
table def "email_standing" "varchar" ( 32 )
table def "id" "integer" NOT NULL PRIMARY KEY AUTOINCREMENT
table def "must_change_password" "boolean" NOT NULL
table def "password_hash" "varchar" ( 255 )
table def "pending_email" "varchar" ( 254 )
table def "public_id" "varchar" ( 36 ) NOT NULL
table def "purged_at" "timestamp_with_timezone_text"
table def "registration_expires_at" "timestamp_with_timezone_text"
table def "session_version" "integer" NOT NULL
table def "status" "varchar" ( 16 ) NOT NULL
table def "updated_at" "timestamp_with_timezone_text" NOT NULL
table def "username" "varchar" ( 64 ) NOT NULL
table options 
-- current schema
index CREATE INDEX "idx_aster_forge_auth_accounts_created" ON "aster_forge_auth_accounts" ( "deleted_at" , "created_at" , "id" )
index CREATE INDEX "idx_aster_forge_auth_accounts_status" ON "aster_forge_auth_accounts" ( "deleted_at" , "status" , "created_at" , "id" )
index CREATE UNIQUE INDEX "idx_aster_forge_auth_accounts_email" ON "aster_forge_auth_accounts" ( "email" )
index CREATE UNIQUE INDEX "idx_aster_forge_auth_accounts_public_id" ON "aster_forge_auth_accounts" ( "public_id" )
index CREATE UNIQUE INDEX "idx_aster_forge_auth_accounts_username" ON "aster_forge_auth_accounts" ( "username" )
table def "access_review_due" "boolean" NOT NULL DEFAULT FALSE
table def "created_at" "timestamp_with_timezone_text" NOT NULL
table def "deleted_at" "timestamp_with_timezone_text"
table def "email" "varchar" ( 254 )
table def "email_proven_at" "timestamp_with_timezone_text"
table def "email_standing" "varchar" ( 32 )
table def "id" "integer" NOT NULL PRIMARY KEY AUTOINCREMENT
table def "must_change_password" "boolean" NOT NULL
table def "password_hash" "varchar" ( 255 )
table def "pending_email" "varchar" ( 254 )
table def "public_id" "varchar" ( 36 ) NOT NULL
table def "purged_at" "timestamp_with_timezone_text"
table def "registration_expires_at" "timestamp_with_timezone_text"
table def "session_version" "integer" NOT NULL
table def "status" "varchar" ( 16 ) NOT NULL
table def "updated_at" "timestamp_with_timezone_text" NOT NULL
table def "username" "varchar" ( 64 ) NOT NULL
table options 
