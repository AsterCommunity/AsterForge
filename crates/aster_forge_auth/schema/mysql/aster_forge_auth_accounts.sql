-- Schema of aster_forge_auth_accounts as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.auth.accounts/m20261208_000001_accounts (released)
-- entry com.astercosm.forge.auth.accounts/m20261209_000001_sessions (released)
-- entry com.astercosm.forge.auth.accounts/m20261209_000002_pending_sign_ins (released)
-- entry com.astercosm.forge.auth.accounts/m20261209_000003_username_holds (released)
-- entry com.astercosm.forge.auth.accounts/m20261210_000002_first_account (released)
-- entry com.astercosm.forge.auth.accounts/m20261212_000001_invitations (released)
-- released schema
item KEY `idx_aster_forge_auth_accounts_created` (`deleted_at`,`created_at`,`id`)
item KEY `idx_aster_forge_auth_accounts_status` (`deleted_at`,`status`,`created_at`,`id`)
item PRIMARY KEY (`id`)
item UNIQUE KEY `idx_aster_forge_auth_accounts_email` (`email`)
item UNIQUE KEY `idx_aster_forge_auth_accounts_public_id` (`public_id`)
item UNIQUE KEY `idx_aster_forge_auth_accounts_username` (`username`)
item `access_review_due` tinyint(1) NOT NULL DEFAULT '0'
item `created_at` datetime(6) NOT NULL
item `deleted_at` datetime(6) DEFAULT NULL
item `email_proven_at` datetime(6) DEFAULT NULL
item `email_standing` varchar(32) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin DEFAULT NULL
item `email` varchar(254) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin DEFAULT NULL
item `id` bigint NOT NULL AUTO_INCREMENT
item `must_change_password` tinyint(1) NOT NULL
item `password_hash` varchar(255) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin DEFAULT NULL
item `pending_email` varchar(254) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin DEFAULT NULL
item `public_id` varchar(36) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `purged_at` datetime(6) DEFAULT NULL
item `registration_expires_at` datetime(6) DEFAULT NULL
item `session_version` bigint NOT NULL
item `status` varchar(16) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `updated_at` datetime(6) NOT NULL
item `username` varchar(64) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
options ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci
-- current schema
item KEY `idx_aster_forge_auth_accounts_created` (`deleted_at`,`created_at`,`id`)
item KEY `idx_aster_forge_auth_accounts_status` (`deleted_at`,`status`,`created_at`,`id`)
item PRIMARY KEY (`id`)
item UNIQUE KEY `idx_aster_forge_auth_accounts_email` (`email`)
item UNIQUE KEY `idx_aster_forge_auth_accounts_public_id` (`public_id`)
item UNIQUE KEY `idx_aster_forge_auth_accounts_username` (`username`)
item `access_review_due` tinyint(1) NOT NULL DEFAULT '0'
item `created_at` datetime(6) NOT NULL
item `deleted_at` datetime(6) DEFAULT NULL
item `email_proven_at` datetime(6) DEFAULT NULL
item `email_standing` varchar(32) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin DEFAULT NULL
item `email` varchar(254) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin DEFAULT NULL
item `id` bigint NOT NULL AUTO_INCREMENT
item `must_change_password` tinyint(1) NOT NULL
item `password_hash` varchar(255) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin DEFAULT NULL
item `pending_email` varchar(254) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin DEFAULT NULL
item `public_id` varchar(36) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `purged_at` datetime(6) DEFAULT NULL
item `registration_expires_at` datetime(6) DEFAULT NULL
item `session_version` bigint NOT NULL
item `status` varchar(16) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `updated_at` datetime(6) NOT NULL
item `username` varchar(64) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
options ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci
