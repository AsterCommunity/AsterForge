-- Schema of aster_forge_auth_sessions as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.auth.accounts/m20261208_000001_accounts (released)
-- entry com.astercosm.forge.auth.accounts/m20261209_000001_sessions (released)
-- entry com.astercosm.forge.auth.accounts/m20261209_000002_pending_sign_ins (released)
-- entry com.astercosm.forge.auth.accounts/m20261209_000003_username_holds (released)
-- entry com.astercosm.forge.auth.accounts/m20261210_000002_first_account (released)
-- entry com.astercosm.forge.auth.accounts/m20261212_000001_invitations (released)
-- released schema
item CONSTRAINT `ck_aster_forge_auth_sessions_kind` CHECK ((((`kind` = _utf8mb4'browser') and (`token_hash` is null) and (`current_refresh_jti` is not null) and (`current_issued_at` is not null) and (`current_access_expires_at` is not null)) or ((`kind` = _utf8mb4'bearer') and (`token_hash` is not null) and (`current_refresh_jti` is null) and (`current_issued_at` is null) and (`current_access_expires_at` is null) and (`previous_refresh_jti` is null) and (`restriction` = _utf8mb4'none') and (`opened_by_reset` = false))))
item CONSTRAINT `fk_aster_forge_auth_sessions_account_id` FOREIGN KEY (`account_id`) REFERENCES `aster_forge_auth_accounts` (`id`) ON DELETE RESTRICT
item KEY `idx_aster_forge_auth_sessions_account` (`account_id`,`revoked_at`)
item KEY `idx_aster_forge_auth_sessions_expiry` (`refresh_expires_at`)
item PRIMARY KEY (`id`)
item UNIQUE KEY `idx_aster_forge_auth_sessions_token_hash` (`token_hash`)
item `account_id` bigint NOT NULL
item `created_at` datetime(6) NOT NULL
item `current_access_expires_at` datetime(6) DEFAULT NULL
item `current_issued_at` datetime(6) DEFAULT NULL
item `current_refresh_jti` varchar(128) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin DEFAULT NULL
item `id` varchar(64) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `kind` varchar(16) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `opened_by_reset` tinyint(1) NOT NULL DEFAULT '0'
item `previous_refresh_jti` varchar(128) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin DEFAULT NULL
item `refresh_expires_at` datetime(6) NOT NULL
item `restriction` varchar(32) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `revoked_at` datetime(6) DEFAULT NULL
item `rotated_at` datetime(6) DEFAULT NULL
item `session_version` bigint NOT NULL
item `signed_in_at` datetime(6) NOT NULL
item `token_hash` varchar(64) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin DEFAULT NULL
options ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci
-- current schema
item CONSTRAINT `ck_aster_forge_auth_sessions_kind` CHECK ((((`kind` = _utf8mb4'browser') and (`token_hash` is null) and (`current_refresh_jti` is not null) and (`current_issued_at` is not null) and (`current_access_expires_at` is not null)) or ((`kind` = _utf8mb4'bearer') and (`token_hash` is not null) and (`current_refresh_jti` is null) and (`current_issued_at` is null) and (`current_access_expires_at` is null) and (`previous_refresh_jti` is null) and (`restriction` = _utf8mb4'none') and (`opened_by_reset` = false))))
item CONSTRAINT `fk_aster_forge_auth_sessions_account_id` FOREIGN KEY (`account_id`) REFERENCES `aster_forge_auth_accounts` (`id`) ON DELETE RESTRICT
item KEY `idx_aster_forge_auth_sessions_account` (`account_id`,`revoked_at`)
item KEY `idx_aster_forge_auth_sessions_expiry` (`refresh_expires_at`)
item PRIMARY KEY (`id`)
item UNIQUE KEY `idx_aster_forge_auth_sessions_token_hash` (`token_hash`)
item `account_id` bigint NOT NULL
item `created_at` datetime(6) NOT NULL
item `current_access_expires_at` datetime(6) DEFAULT NULL
item `current_issued_at` datetime(6) DEFAULT NULL
item `current_refresh_jti` varchar(128) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin DEFAULT NULL
item `id` varchar(64) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `kind` varchar(16) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `opened_by_reset` tinyint(1) NOT NULL DEFAULT '0'
item `previous_refresh_jti` varchar(128) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin DEFAULT NULL
item `refresh_expires_at` datetime(6) NOT NULL
item `restriction` varchar(32) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `revoked_at` datetime(6) DEFAULT NULL
item `rotated_at` datetime(6) DEFAULT NULL
item `session_version` bigint NOT NULL
item `signed_in_at` datetime(6) NOT NULL
item `token_hash` varchar(64) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin DEFAULT NULL
options ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci
