-- Schema of aster_forge_runtime_leases as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.runtime/m20261204_000001_runtime_leases (released)
-- released schema
item PRIMARY KEY (`lease_id`)
item `created_at` datetime(6) NOT NULL
item `expires_at` datetime(6) NOT NULL
item `generation` bigint NOT NULL DEFAULT '0'
item `last_renewed_at` datetime(6) NOT NULL
item `lease_id` varchar(191) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `owner_id` varchar(191) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `updated_at` datetime(6) NOT NULL
options ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci
-- current schema
item PRIMARY KEY (`lease_id`)
item `created_at` datetime(6) NOT NULL
item `expires_at` datetime(6) NOT NULL
item `generation` bigint NOT NULL DEFAULT '0'
item `last_renewed_at` datetime(6) NOT NULL
item `lease_id` varchar(191) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `owner_id` varchar(191) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `updated_at` datetime(6) NOT NULL
options ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci
