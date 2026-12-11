-- Schema of aster_forge_external_auth_pending_flows as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.external_auth/m20261203_000001_external_auth_identities (released)
-- entry com.astercosm.forge.external_auth/m20261203_000002_external_auth_login_flows (released)
-- entry com.astercosm.forge.external_auth/m20261203_000003_external_auth_pending_flows (released)
-- released schema
item KEY `idx_aster_forge_external_auth_pending_flows_expires_at` (`expires_at`)
item PRIMARY KEY (`flow_hash`)
item `browser_binding_hash` varchar(64) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `consumed_at` datetime(6) DEFAULT NULL
item `created_at` datetime(6) NOT NULL
item `display_name` varchar(255) DEFAULT NULL
item `expires_at` datetime(6) NOT NULL
item `flow_hash` varchar(64) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `identity_namespace` varchar(512) NOT NULL
item `preferred_username` varchar(255) DEFAULT NULL
item `provider_email` varchar(255) DEFAULT NULL
item `provider_id` bigint NOT NULL
item `return_path` varchar(2048) NOT NULL
item `subject` varchar(255) NOT NULL
options ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci
-- current schema
item KEY `idx_aster_forge_external_auth_pending_flows_expires_at` (`expires_at`)
item PRIMARY KEY (`flow_hash`)
item `browser_binding_hash` varchar(64) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `consumed_at` datetime(6) DEFAULT NULL
item `created_at` datetime(6) NOT NULL
item `display_name` varchar(255) DEFAULT NULL
item `expires_at` datetime(6) NOT NULL
item `flow_hash` varchar(64) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `identity_namespace` varchar(512) NOT NULL
item `preferred_username` varchar(255) DEFAULT NULL
item `provider_email` varchar(255) DEFAULT NULL
item `provider_id` bigint NOT NULL
item `return_path` varchar(2048) NOT NULL
item `subject` varchar(255) NOT NULL
options ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci
