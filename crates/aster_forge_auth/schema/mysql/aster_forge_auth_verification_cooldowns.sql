-- Schema of aster_forge_auth_verification_cooldowns as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.auth/m20261203_000001_verification_tokens (released)
-- entry com.astercosm.forge.auth/m20261203_000002_verification_cooldowns (released)
-- released schema
item KEY `idx_aster_forge_auth_verification_cooldowns_available_at` (`available_at`)
item PRIMARY KEY (`subject_digest`,`purpose`,`period_secs`,`slot`)
item `available_at` datetime(6) NOT NULL
item `period_secs` int NOT NULL
item `purpose` varchar(128) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `slot` smallint NOT NULL
item `subject_digest` varchar(64) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
options ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci
-- current schema
item KEY `idx_aster_forge_auth_verification_cooldowns_available_at` (`available_at`)
item PRIMARY KEY (`subject_digest`,`purpose`,`period_secs`,`slot`)
item `available_at` datetime(6) NOT NULL
item `period_secs` int NOT NULL
item `purpose` varchar(128) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `slot` smallint NOT NULL
item `subject_digest` varchar(64) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
options ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci
