-- Schema of aster_forge_auth_invitations as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.auth.accounts/m20261208_000001_accounts (released)
-- entry com.astercosm.forge.auth.accounts/m20261209_000001_sessions (released)
-- entry com.astercosm.forge.auth.accounts/m20261209_000002_pending_sign_ins (released)
-- entry com.astercosm.forge.auth.accounts/m20261209_000003_username_holds (released)
-- entry com.astercosm.forge.auth.accounts/m20261210_000002_first_account (released)
-- entry com.astercosm.forge.auth.accounts/m20261212_000001_invitations (released)
-- released schema
item KEY `idx_aster_forge_auth_invitations_email` (`email`,`status`)
item KEY `idx_aster_forge_auth_invitations_issued` (`issued_at`,`id`)
item PRIMARY KEY (`id`)
item `accepted_account_id` bigint DEFAULT NULL
item `email` varchar(254) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin DEFAULT NULL
item `ended_at` datetime(6) DEFAULT NULL
item `expires_at` datetime(6) NOT NULL
item `id` bigint NOT NULL AUTO_INCREMENT
item `issued_at` datetime(6) NOT NULL
item `issued_by` bigint DEFAULT NULL
item `status` varchar(16) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
options ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci
-- current schema
item KEY `idx_aster_forge_auth_invitations_email` (`email`,`status`)
item KEY `idx_aster_forge_auth_invitations_issued` (`issued_at`,`id`)
item PRIMARY KEY (`id`)
item `accepted_account_id` bigint DEFAULT NULL
item `email` varchar(254) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin DEFAULT NULL
item `ended_at` datetime(6) DEFAULT NULL
item `expires_at` datetime(6) NOT NULL
item `id` bigint NOT NULL AUTO_INCREMENT
item `issued_at` datetime(6) NOT NULL
item `issued_by` bigint DEFAULT NULL
item `status` varchar(16) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
options ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci
