-- Schema of aster_forge_external_auth_identities as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.external_auth/m20261203_000001_external_auth_identities (released)
-- entry com.astercosm.forge.external_auth/m20261203_000002_external_auth_login_flows (released)
-- entry com.astercosm.forge.external_auth/m20261203_000003_external_auth_pending_flows (released)
-- released schema
item CONSTRAINT `fk_aster_forge_external_auth_identities_account_id` FOREIGN KEY (`account_id`) REFERENCES `aster_forge_auth_accounts` (`id`) ON DELETE RESTRICT
item KEY `idx_aster_forge_external_auth_identities_account_created_id` (`account_id`,`created_at`,`id`)
item PRIMARY KEY (`id`)
item UNIQUE KEY `idx_aster_forge_external_auth_identities_account_provider` (`account_id`,`provider_id`)
item UNIQUE KEY `idx_aster_forge_external_auth_identities_namespace_subject` (`identity_namespace`,`subject`)
item UNIQUE KEY `idx_aster_forge_external_auth_identities_provider_subject` (`provider_id`,`subject`)
item `account_id` bigint NOT NULL
item `created_at` datetime(6) NOT NULL
item `display_name_snapshot` varchar(255) DEFAULT NULL
item `email_snapshot` varchar(255) DEFAULT NULL
item `id` bigint NOT NULL AUTO_INCREMENT
item `identity_namespace` varchar(512) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `last_login_at` datetime(6) DEFAULT NULL
item `provider_id` bigint NOT NULL
item `subject` varchar(255) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `updated_at` datetime(6) NOT NULL
options ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci
-- current schema
item CONSTRAINT `fk_aster_forge_external_auth_identities_account_id` FOREIGN KEY (`account_id`) REFERENCES `aster_forge_auth_accounts` (`id`) ON DELETE RESTRICT
item KEY `idx_aster_forge_external_auth_identities_account_created_id` (`account_id`,`created_at`,`id`)
item PRIMARY KEY (`id`)
item UNIQUE KEY `idx_aster_forge_external_auth_identities_account_provider` (`account_id`,`provider_id`)
item UNIQUE KEY `idx_aster_forge_external_auth_identities_namespace_subject` (`identity_namespace`,`subject`)
item UNIQUE KEY `idx_aster_forge_external_auth_identities_provider_subject` (`provider_id`,`subject`)
item `account_id` bigint NOT NULL
item `created_at` datetime(6) NOT NULL
item `display_name_snapshot` varchar(255) DEFAULT NULL
item `email_snapshot` varchar(255) DEFAULT NULL
item `id` bigint NOT NULL AUTO_INCREMENT
item `identity_namespace` varchar(512) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `last_login_at` datetime(6) DEFAULT NULL
item `provider_id` bigint NOT NULL
item `subject` varchar(255) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `updated_at` datetime(6) NOT NULL
options ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci
