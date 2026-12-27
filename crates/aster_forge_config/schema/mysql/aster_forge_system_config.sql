-- Schema of aster_forge_system_config as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.config/m20261204_000001_system_config (released)
-- entry com.astercosm.forge.config/m20261223_000001_system_config_lock (released)
-- released schema
item PRIMARY KEY (`id`)
item UNIQUE KEY `idx_aster_forge_system_config_key_unique` (`key`)
item `category` varchar(64) NOT NULL
item `description` varchar(512) NOT NULL
item `id` bigint NOT NULL AUTO_INCREMENT
item `is_sensitive` tinyint(1) NOT NULL DEFAULT '0'
item `key` varchar(128) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `namespace` varchar(64) NOT NULL DEFAULT ''
item `requires_restart` tinyint(1) NOT NULL DEFAULT '0'
item `source` varchar(16) NOT NULL DEFAULT 'system'
item `updated_at` datetime(6) NOT NULL
item `updated_by` bigint DEFAULT NULL
item `value_type` varchar(32) NOT NULL DEFAULT 'string'
item `value` text NOT NULL
item `visibility` varchar(16) NOT NULL DEFAULT 'private'
options ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci
-- current schema
item PRIMARY KEY (`id`)
item UNIQUE KEY `idx_aster_forge_system_config_key_unique` (`key`)
item `category` varchar(64) NOT NULL
item `description` varchar(512) NOT NULL
item `id` bigint NOT NULL AUTO_INCREMENT
item `is_sensitive` tinyint(1) NOT NULL DEFAULT '0'
item `key` varchar(128) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `namespace` varchar(64) NOT NULL DEFAULT ''
item `requires_restart` tinyint(1) NOT NULL DEFAULT '0'
item `source` varchar(16) NOT NULL DEFAULT 'system'
item `updated_at` datetime(6) NOT NULL
item `updated_by` bigint DEFAULT NULL
item `value_type` varchar(32) NOT NULL DEFAULT 'string'
item `value` text NOT NULL
item `visibility` varchar(16) NOT NULL DEFAULT 'private'
options ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci
