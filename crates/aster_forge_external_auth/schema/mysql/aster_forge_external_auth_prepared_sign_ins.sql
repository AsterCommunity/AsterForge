-- Schema of aster_forge_external_auth_prepared_sign_ins as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.external_auth/m20261203_000001_external_auth_identities
-- entry com.astercosm.forge.external_auth/m20261203_000002_external_auth_login_flows
-- entry com.astercosm.forge.external_auth/m20261203_000003_external_auth_pending_flows
-- entry com.astercosm.forge.external_auth/m20261203_000004_external_auth_prepared_sign_ins
-- current schema
item CONSTRAINT `fk_aster_forge_external_auth_prepared_sign_ins_account_id` FOREIGN KEY (`account_id`) REFERENCES `aster_forge_auth_accounts` (`id`) ON DELETE RESTRICT
item PRIMARY KEY (`account_id`)
item UNIQUE KEY `idx_aster_forge_external_auth_prepared_sign_ins_external_id` (`id_kind`,`identity_namespace`,`external_id`)
item `account_id` bigint NOT NULL
item `external_id` varchar(255) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin DEFAULT NULL
item `id_kind` smallint DEFAULT NULL
item `identity_namespace` varchar(512) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `method` varchar(32) NOT NULL
item `provider_id` bigint DEFAULT NULL
options ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci
