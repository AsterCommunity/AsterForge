-- Schema of aster_forge_system_config_lock as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.config/m20261204_000001_system_config (released)
-- entry com.astercosm.forge.config/m20261223_000001_system_config_lock (released)
-- released schema
item PRIMARY KEY (`id`)
item UNIQUE KEY `idx_aster_forge_system_config_lock_name_unique` (`name`)
item `id` bigint NOT NULL AUTO_INCREMENT
item `name` varchar(128) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
options ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci
-- current schema
item PRIMARY KEY (`id`)
item UNIQUE KEY `idx_aster_forge_system_config_lock_name_unique` (`name`)
item `id` bigint NOT NULL AUTO_INCREMENT
item `name` varchar(128) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
options ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci
