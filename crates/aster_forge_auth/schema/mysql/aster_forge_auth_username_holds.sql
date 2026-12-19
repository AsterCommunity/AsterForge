-- Schema of aster_forge_auth_username_holds as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.auth.accounts/m20261208_000001_accounts (released)
-- entry com.astercosm.forge.auth.accounts/m20261209_000001_sessions (released)
-- entry com.astercosm.forge.auth.accounts/m20261209_000002_pending_sign_ins (released)
-- entry com.astercosm.forge.auth.accounts/m20261209_000003_username_holds (released)
-- entry com.astercosm.forge.auth.accounts/m20261210_000002_first_account (released)
-- entry com.astercosm.forge.auth.accounts/m20261212_000001_invitations (released)
-- released schema
item KEY `idx_aster_forge_auth_username_holds_held_until` (`held_until`)
item PRIMARY KEY (`username`)
item `held_until` datetime(6) NOT NULL
item `username` varchar(64) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
options ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci
-- current schema
item KEY `idx_aster_forge_auth_username_holds_held_until` (`held_until`)
item PRIMARY KEY (`username`)
item `held_until` datetime(6) NOT NULL
item `username` varchar(64) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
options ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci
