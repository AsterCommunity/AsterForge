-- Schema of aster_forge_auth_pending_sign_ins as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.auth.accounts/m20261208_000001_accounts (released)
-- entry com.astercosm.forge.auth.accounts/m20261209_000001_sessions (released)
-- entry com.astercosm.forge.auth.accounts/m20261209_000002_pending_sign_ins (released)
-- entry com.astercosm.forge.auth.accounts/m20261209_000003_username_holds (released)
-- entry com.astercosm.forge.auth.accounts/m20261210_000002_first_account (released)
-- entry com.astercosm.forge.auth.accounts/m20261212_000001_invitations (released)
-- released schema
item CONSTRAINT `fk_aster_forge_auth_pending_sign_ins_account_id` FOREIGN KEY (`account_id`) REFERENCES `aster_forge_auth_accounts` (`id`) ON DELETE RESTRICT
item KEY `idx_aster_forge_auth_pending_sign_ins_account` (`account_id`,`created_at`)
item KEY `idx_aster_forge_auth_pending_sign_ins_expiry` (`expires_at`)
item PRIMARY KEY (`id`)
item UNIQUE KEY `idx_aster_forge_auth_pending_sign_ins_token_hash` (`token_hash`)
item `account_id` bigint NOT NULL
item `created_at` datetime(6) NOT NULL
item `expires_at` datetime(6) NOT NULL
item `id` varchar(64) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `opened_by_reset` tinyint(1) NOT NULL DEFAULT '0'
item `session_version` bigint NOT NULL
item `token_hash` varchar(64) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
options ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci
-- current schema
item CONSTRAINT `fk_aster_forge_auth_pending_sign_ins_account_id` FOREIGN KEY (`account_id`) REFERENCES `aster_forge_auth_accounts` (`id`) ON DELETE RESTRICT
item KEY `idx_aster_forge_auth_pending_sign_ins_account` (`account_id`,`created_at`)
item KEY `idx_aster_forge_auth_pending_sign_ins_expiry` (`expires_at`)
item PRIMARY KEY (`id`)
item UNIQUE KEY `idx_aster_forge_auth_pending_sign_ins_token_hash` (`token_hash`)
item `account_id` bigint NOT NULL
item `created_at` datetime(6) NOT NULL
item `expires_at` datetime(6) NOT NULL
item `id` varchar(64) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `opened_by_reset` tinyint(1) NOT NULL DEFAULT '0'
item `session_version` bigint NOT NULL
item `token_hash` varchar(64) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
options ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci
