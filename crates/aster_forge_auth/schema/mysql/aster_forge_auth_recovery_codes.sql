-- Schema of aster_forge_auth_recovery_codes as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.auth.mfa/m20261203_000001_totp_factors (released)
-- entry com.astercosm.forge.auth.mfa/m20261203_000002_recovery_codes (released)
-- released schema
item CONSTRAINT `fk_aster_forge_auth_recovery_codes_account_id` FOREIGN KEY (`account_id`) REFERENCES `aster_forge_auth_accounts` (`id`) ON DELETE RESTRICT
item PRIMARY KEY (`id`)
item UNIQUE KEY `idx_aster_forge_auth_recovery_codes_account_hash` (`account_id`,`code_hash`)
item `account_id` bigint NOT NULL
item `code_hash` varchar(64) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `created_at` datetime(6) NOT NULL
item `id` bigint NOT NULL AUTO_INCREMENT
item `used_at` datetime(6) DEFAULT NULL
options ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci
-- current schema
item CONSTRAINT `fk_aster_forge_auth_recovery_codes_account_id` FOREIGN KEY (`account_id`) REFERENCES `aster_forge_auth_accounts` (`id`) ON DELETE RESTRICT
item PRIMARY KEY (`id`)
item UNIQUE KEY `idx_aster_forge_auth_recovery_codes_account_hash` (`account_id`,`code_hash`)
item `account_id` bigint NOT NULL
item `code_hash` varchar(64) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `created_at` datetime(6) NOT NULL
item `id` bigint NOT NULL AUTO_INCREMENT
item `used_at` datetime(6) DEFAULT NULL
options ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci
