-- Schema of aster_forge_external_auth_prepared_sign_ins as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.external_auth/m20261203_000001_external_auth_identities
-- entry com.astercosm.forge.external_auth/m20261203_000002_external_auth_login_flows
-- entry com.astercosm.forge.external_auth/m20261203_000003_external_auth_pending_flows
-- entry com.astercosm.forge.external_auth/m20261203_000004_external_auth_prepared_sign_ins
-- current schema
index CREATE UNIQUE INDEX "idx_aster_forge_external_auth_prepared_sign_ins_external_id" ON "aster_forge_external_auth_prepared_sign_ins" ( "id_kind" , "identity_namespace" , "external_id" )
table def "account_id" "integer" NOT NULL PRIMARY KEY
table def "external_id" "varchar" ( 255 )
table def "id_kind" "smallint"
table def "identity_namespace" "varchar" ( 512 ) NOT NULL
table def "method" "varchar" ( 32 ) NOT NULL
table def "provider_id" "integer"
table def FOREIGN KEY ( "account_id" ) REFERENCES "aster_forge_auth_accounts" ( "id" ) ON DELETE RESTRICT
table options 
