-- Schema of aster_forge_external_auth_login_flows as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.external_auth/m20261203_000001_external_auth_identities (released)
-- entry com.astercosm.forge.external_auth/m20261203_000002_external_auth_login_flows (released)
-- entry com.astercosm.forge.external_auth/m20261203_000003_external_auth_pending_flows (released)
-- released schema
index CREATE INDEX "idx_aster_forge_external_auth_login_flows_expires_at" ON "aster_forge_external_auth_login_flows" ( "expires_at" )
table def "browser_binding_hash" "varchar" ( 64 ) NOT NULL
table def "consumed_at" "timestamp_with_timezone_text"
table def "created_at" "timestamp_with_timezone_text" NOT NULL
table def "expires_at" "timestamp_with_timezone_text" NOT NULL
table def "nonce" "varchar" ( 512 )
table def "pkce_verifier" "varchar" ( 256 )
table def "provider_id" "integer" NOT NULL
table def "redirect_uri" "varchar" ( 2048 ) NOT NULL
table def "return_path" "varchar" ( 2048 ) NOT NULL
table def "state_hash" "varchar" ( 64 ) NOT NULL PRIMARY KEY
table options 
-- current schema
index CREATE INDEX "idx_aster_forge_external_auth_login_flows_expires_at" ON "aster_forge_external_auth_login_flows" ( "expires_at" )
table def "browser_binding_hash" "varchar" ( 64 ) NOT NULL
table def "consumed_at" "timestamp_with_timezone_text"
table def "created_at" "timestamp_with_timezone_text" NOT NULL
table def "expires_at" "timestamp_with_timezone_text" NOT NULL
table def "nonce" "varchar" ( 512 )
table def "pkce_verifier" "varchar" ( 256 )
table def "provider_id" "integer" NOT NULL
table def "redirect_uri" "varchar" ( 2048 ) NOT NULL
table def "return_path" "varchar" ( 2048 ) NOT NULL
table def "state_hash" "varchar" ( 64 ) NOT NULL PRIMARY KEY
table options 
