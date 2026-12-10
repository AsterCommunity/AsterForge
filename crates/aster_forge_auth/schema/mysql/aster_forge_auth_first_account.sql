-- Schema of aster_forge_auth_first_account as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.auth.accounts/m20261208_000001_accounts
-- entry com.astercosm.forge.auth.accounts/m20261209_000001_sessions
-- entry com.astercosm.forge.auth.accounts/m20261209_000002_pending_sign_ins
-- entry com.astercosm.forge.auth.accounts/m20261209_000003_username_holds
-- entry com.astercosm.forge.auth.accounts/m20261210_000001_registration_expiry
-- entry com.astercosm.forge.auth.accounts/m20261210_000002_first_account
-- entry com.astercosm.forge.auth.accounts/m20261211_000001_access_review
-- current schema
item PRIMARY KEY (`id`)
item `created_at` datetime(6) NOT NULL
item `id` int NOT NULL
options ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci
