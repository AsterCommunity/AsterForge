-- Schema of aster_forge_auth_verification_tokens as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.auth/m20261203_000001_verification_tokens (released)
-- entry com.astercosm.forge.auth/m20261203_000002_verification_cooldowns (released)
-- released schema
item KEY `idx_aster_forge_auth_verification_tokens_expires_at` (`expires_at`)
item PRIMARY KEY (`subject`,`purpose`)
item UNIQUE KEY `idx_aster_forge_auth_verification_tokens_token_hash` (`token_hash`)
item `attempts_left` smallint NOT NULL
item `binding` varchar(320) DEFAULT NULL
item `consumed_at` datetime(6) DEFAULT NULL
item `expires_at` datetime(6) NOT NULL
item `issue_id` varchar(32) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `issued_at` datetime(6) NOT NULL
item `kind` varchar(8) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `purpose` varchar(128) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `subject` varchar(191) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `target` varchar(320) DEFAULT NULL
item `token_hash` varchar(64) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
options ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci
-- current schema
item KEY `idx_aster_forge_auth_verification_tokens_expires_at` (`expires_at`)
item PRIMARY KEY (`subject`,`purpose`)
item UNIQUE KEY `idx_aster_forge_auth_verification_tokens_token_hash` (`token_hash`)
item `attempts_left` smallint NOT NULL
item `binding` varchar(320) DEFAULT NULL
item `consumed_at` datetime(6) DEFAULT NULL
item `expires_at` datetime(6) NOT NULL
item `issue_id` varchar(32) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `issued_at` datetime(6) NOT NULL
item `kind` varchar(8) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `purpose` varchar(128) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `subject` varchar(191) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `target` varchar(320) DEFAULT NULL
item `token_hash` varchar(64) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
options ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci
