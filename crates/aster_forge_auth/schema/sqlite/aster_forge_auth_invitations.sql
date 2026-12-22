-- Schema of aster_forge_auth_invitations as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.auth.accounts/m20261208_000001_accounts (released)
-- entry com.astercosm.forge.auth.accounts/m20261209_000001_sessions (released)
-- entry com.astercosm.forge.auth.accounts/m20261209_000002_pending_sign_ins (released)
-- entry com.astercosm.forge.auth.accounts/m20261209_000003_username_holds (released)
-- entry com.astercosm.forge.auth.accounts/m20261210_000002_first_account (released)
-- entry com.astercosm.forge.auth.accounts/m20261212_000001_invitations (released)
-- released schema
index CREATE INDEX "idx_aster_forge_auth_invitations_email" ON "aster_forge_auth_invitations" ( "email" , "status" )
index CREATE INDEX "idx_aster_forge_auth_invitations_issued" ON "aster_forge_auth_invitations" ( "issued_at" , "id" )
table def "accepted_account_id" "integer"
table def "email" "varchar" ( 254 )
table def "ended_at" "timestamp_with_timezone_text"
table def "expires_at" "timestamp_with_timezone_text" NOT NULL
table def "id" "integer" NOT NULL PRIMARY KEY AUTOINCREMENT
table def "issued_at" "timestamp_with_timezone_text" NOT NULL
table def "issued_by" "integer"
table def "status" "varchar" ( 16 ) NOT NULL
table options 
-- current schema
index CREATE INDEX "idx_aster_forge_auth_invitations_email" ON "aster_forge_auth_invitations" ( "email" , "status" )
index CREATE INDEX "idx_aster_forge_auth_invitations_issued" ON "aster_forge_auth_invitations" ( "issued_at" , "id" )
table def "accepted_account_id" "integer"
table def "email" "varchar" ( 254 )
table def "ended_at" "timestamp_with_timezone_text"
table def "expires_at" "timestamp_with_timezone_text" NOT NULL
table def "id" "integer" NOT NULL PRIMARY KEY AUTOINCREMENT
table def "issued_at" "timestamp_with_timezone_text" NOT NULL
table def "issued_by" "integer"
table def "status" "varchar" ( 16 ) NOT NULL
table options 
