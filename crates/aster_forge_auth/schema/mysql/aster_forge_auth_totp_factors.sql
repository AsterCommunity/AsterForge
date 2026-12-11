-- Schema of aster_forge_auth_totp_factors as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.auth.mfa/m20261203_000001_totp_factors (released)
-- entry com.astercosm.forge.auth.mfa/m20261203_000002_recovery_codes (released)
-- released schema
item CONSTRAINT `fk_aster_forge_auth_totp_factors_account_id` FOREIGN KEY (`account_id`) REFERENCES `aster_forge_auth_accounts` (`id`) ON DELETE RESTRICT
item PRIMARY KEY (`account_id`)
item `account_id` bigint NOT NULL
item `enabled_at` datetime(6) DEFAULT NULL
item `last_used_step` bigint DEFAULT NULL
item `pending_envelope` varchar(512) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin DEFAULT NULL
item `pending_expires_at` datetime(6) DEFAULT NULL
item `secret_envelope` varchar(512) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin DEFAULT NULL
item `updated_at` datetime(6) NOT NULL
options ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci
-- current schema
item CONSTRAINT `fk_aster_forge_auth_totp_factors_account_id` FOREIGN KEY (`account_id`) REFERENCES `aster_forge_auth_accounts` (`id`) ON DELETE RESTRICT
item PRIMARY KEY (`account_id`)
item `account_id` bigint NOT NULL
item `enabled_at` datetime(6) DEFAULT NULL
item `last_used_step` bigint DEFAULT NULL
item `pending_envelope` varchar(512) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin DEFAULT NULL
item `pending_expires_at` datetime(6) DEFAULT NULL
item `secret_envelope` varchar(512) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin DEFAULT NULL
item `updated_at` datetime(6) NOT NULL
options ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci
