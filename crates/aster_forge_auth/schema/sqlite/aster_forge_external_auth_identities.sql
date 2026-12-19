-- Schema of aster_forge_external_auth_identities as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.external_auth/m20261203_000001_external_auth_identities (released)
-- entry com.astercosm.forge.external_auth/m20261203_000002_external_auth_login_flows (released)
-- entry com.astercosm.forge.external_auth/m20261203_000003_external_auth_pending_flows (released)
-- released schema
index CREATE INDEX "idx_aster_forge_external_auth_identities_account_created_id" ON "aster_forge_external_auth_identities" ( "account_id" , "created_at" , "id" )
index CREATE UNIQUE INDEX "idx_aster_forge_external_auth_identities_account_provider" ON "aster_forge_external_auth_identities" ( "account_id" , "provider_id" )
index CREATE UNIQUE INDEX "idx_aster_forge_external_auth_identities_namespace_subject" ON "aster_forge_external_auth_identities" ( "identity_namespace" , "subject" )
index CREATE UNIQUE INDEX "idx_aster_forge_external_auth_identities_provider_subject" ON "aster_forge_external_auth_identities" ( "provider_id" , "subject" )
table def "account_id" "integer" NOT NULL
table def "created_at" "timestamp_with_timezone_text" NOT NULL
table def "display_name_snapshot" "varchar" ( 255 )
table def "email_snapshot" "varchar" ( 255 )
table def "id" "integer" NOT NULL PRIMARY KEY AUTOINCREMENT
table def "identity_namespace" "varchar" ( 512 ) NOT NULL
table def "last_login_at" "timestamp_with_timezone_text"
table def "provider_id" "integer" NOT NULL
table def "subject" "varchar" ( 255 ) NOT NULL
table def "updated_at" "timestamp_with_timezone_text" NOT NULL
table def FOREIGN KEY ( "account_id" ) REFERENCES "aster_forge_auth_accounts" ( "id" ) ON DELETE RESTRICT
table options 
-- current schema
index CREATE INDEX "idx_aster_forge_external_auth_identities_account_created_id" ON "aster_forge_external_auth_identities" ( "account_id" , "created_at" , "id" )
index CREATE UNIQUE INDEX "idx_aster_forge_external_auth_identities_account_provider" ON "aster_forge_external_auth_identities" ( "account_id" , "provider_id" )
index CREATE UNIQUE INDEX "idx_aster_forge_external_auth_identities_namespace_subject" ON "aster_forge_external_auth_identities" ( "identity_namespace" , "subject" )
index CREATE UNIQUE INDEX "idx_aster_forge_external_auth_identities_provider_subject" ON "aster_forge_external_auth_identities" ( "provider_id" , "subject" )
table def "account_id" "integer" NOT NULL
table def "created_at" "timestamp_with_timezone_text" NOT NULL
table def "display_name_snapshot" "varchar" ( 255 )
table def "email_snapshot" "varchar" ( 255 )
table def "id" "integer" NOT NULL PRIMARY KEY AUTOINCREMENT
table def "identity_namespace" "varchar" ( 512 ) NOT NULL
table def "last_login_at" "timestamp_with_timezone_text"
table def "provider_id" "integer" NOT NULL
table def "subject" "varchar" ( 255 ) NOT NULL
table def "updated_at" "timestamp_with_timezone_text" NOT NULL
table def FOREIGN KEY ( "account_id" ) REFERENCES "aster_forge_auth_accounts" ( "id" ) ON DELETE RESTRICT
table options 
